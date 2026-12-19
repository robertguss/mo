use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs;
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_COMMAND_ARG_BYTES, MO_LIMIT_COMMAND_ARGS, MO_LIMIT_COMMAND_DURATION_US,
    MO_LIMIT_COMMAND_MEMORY, MO_LIMIT_COMMAND_OUTPUT_BYTES, MO_LIMIT_HOST_PATH_SIZE,
    MO_LIMIT_OPEN_FOLDERS, MO_LIMIT_OPEN_PROCESSES, MO_LIMIT_VALUE_BYTES,
};
#[cfg(unix)]
use mo_heap::HeapBudget;
use mo_heap::{Heap, ScratchGuard, Value};
#[cfg(unix)]
use rustix::fs::{Access, AtFlags, CWD, FileType, OFlags, access, fcntl_setfl, fstat, statat};
#[cfg(unix)]
use rustix::io::fcntl_dupfd_cloexec;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

use crate::HostError;
#[cfg(unix)]
use crate::confine::ExecDeadline;
use crate::files_common::{
    FileStatus, find_case_tag, is_reserved_service_store_path, join_path, normalize_path,
};
#[cfg(unix)]
use crate::real_files::{
    PathMode, ProtectedStoreIds, ResolverState, dir_fd_path, resolve_checked, stat_identity,
};

#[cfg(unix)]
struct RealCommandCap {
    fd: OwnedFd,
    pending: bool,
    forbidden: bool,
    protect_service_stores: bool,
    at_protected_root: bool,
    #[cfg(test)]
    allow_unconfined: bool,
    prefix: Option<String>,
    allowed: Option<Vec<String>>,
    loopback: crate::network::LoopbackAccess,
    profile: Rc<CommandProfile>,
    open_folders: std::sync::Arc<crate::HandleCounter>,
}

#[cfg(unix)]
impl Drop for RealCommandCap {
    fn drop(&mut self) {
        self.open_folders.release();
    }
}

#[derive(Clone)]
pub(crate) struct FakeCommandCap {
    replies: Rc<std::collections::HashMap<Vec<u8>, Vec<u8>>>,
    prefix: Option<String>,
    forbidden: bool,
    allowed: Option<Vec<String>>,
    loopback: crate::network::LoopbackAccess,
    next_pid: Rc<Cell<i64>>,
}

#[cfg(unix)]
#[derive(Clone, Default)]
struct CommandProfile {
    env: Vec<(String, String)>,
    paths: Vec<crate::confine::CommandPath>,
}

enum CommandCap {
    #[cfg(unix)]
    Real(RealCommandCap),
    Fake(FakeCommandCap),
}

#[cfg(unix)]
type CapturedProcessOutput = Result<(i64, Vec<u8>, Vec<u8>), &'static str>;

pub(crate) struct CommandCounters<'a> {
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
    pub open_folders: &'a std::sync::Arc<crate::HandleCounter>,
    pub open_processes: &'a std::sync::Arc<crate::HandleCounter>,
}

#[cfg(unix)]
struct PipeDrainInner {
    buf: VecDeque<u8>,
    total_bytes: usize,
    eof: bool,
    error: Option<PipeError>,
    budget: HeapBudget,
}

#[cfg(unix)]
impl Drop for PipeDrainInner {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            self.budget.release(self.buf.len());
            self.buf.clear();
        }
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum PipeError {
    TooLarge,
    Heap,
}

#[cfg(unix)]
struct PipeDrainer {
    shared: Arc<(Mutex<PipeDrainInner>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

#[cfg(unix)]
struct RealProcessState {
    pid: i64,
    raw_pid: u32,
    child: Child,
    reaped: bool,
    exit_status: Option<ExitStatus>,
    out_reader: Option<PipeDrainer>,
    err_reader: Option<PipeDrainer>,
    captured: Option<CapturedProcessOutput>,
    poll_done: Option<Result<i64, &'static str>>,
    _tmp_guard: TempDirGuard,
}

#[cfg(unix)]
struct RealProcessCap {
    state: RefCell<Option<RealProcessState>>,
    open_processes: std::sync::Arc<crate::HandleCounter>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn child_exited_nowait(child: &Child) -> bool {
    if let Ok(raw) = i32::try_from(child.id())
        && let Some(pid) = Pid::from_raw(raw)
    {
        return matches!(
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ),
            Ok(Some(_))
        );
    }
    false
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn child_exited_nowait(_child: &Child) -> bool {
    false
}

#[cfg(unix)]
fn reap_and_kill_tree(st: &mut RealProcessState) {
    if !st.reaped {
        crate::confine::kill_child_tree(st.raw_pid);
        let _ = st.child.kill();
        st.exit_status = st.child.wait().ok();
        st.reaped = true;
    }
}

#[cfg(unix)]
fn take_drainer_bounded(
    drainer_opt: &mut Option<PipeDrainer>,
    budget: Duration,
) -> Result<Option<Vec<u8>>, PipeError> {
    let Some(mut d) = drainer_opt.take() else {
        return Ok(None);
    };
    let (lock, cv) = &*d.shared;
    let deadline = Instant::now() + budget;
    let mut inner = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !inner.eof && !matches!(inner.error, Some(PipeError::Heap)) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let rem = deadline - now;
        let (guard, wait_res) = cv
            .wait_timeout(inner, rem)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner = guard;
        if !inner.eof && wait_res.timed_out() {
            break;
        }
    }
    let finished = inner.eof;
    let err = inner.error;
    let result = if let Some(pipe_err) = err {
        if !inner.buf.is_empty() {
            inner.budget.release(inner.buf.len());
            inner.buf.clear();
        }
        Err(pipe_err)
    } else if finished {
        let bytes: Vec<u8> = inner.buf.drain(..).collect();
        if !bytes.is_empty() {
            inner.budget.release(bytes.len());
        }
        Ok(Some(bytes))
    } else {
        if !inner.buf.is_empty() {
            inner.budget.release(inner.buf.len());
            inner.buf.clear();
        }
        Ok(None)
    };
    drop(inner);
    if (finished || matches!(err, Some(PipeError::Heap)))
        && let Some(h) = d.handle.take()
    {
        let _ = h.join();
    }
    result
}

#[cfg(unix)]
fn poll_drainer_chunk(
    drainer: &Option<PipeDrainer>,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool), PipeError> {
    let Some(d) = drainer else {
        return Ok((Vec::new(), true));
    };
    let mut inner = d
        .shared
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(err) = inner.error {
        return Err(err);
    }
    let take_len = max_bytes.min(inner.buf.len());
    let out: Vec<u8> = inner.buf.drain(..take_len).collect();
    if !out.is_empty() {
        inner.budget.release(out.len());
    }
    let drained = inner.eof && inner.buf.is_empty();
    Ok((out, drained))
}

#[cfg(unix)]
impl Drop for RealProcessCap {
    fn drop(&mut self) {
        if let Some(st) = self.state.get_mut().as_mut() {
            reap_and_kill_tree(st);
            let _ = take_drainer_bounded(&mut st.out_reader, Duration::from_millis(250));
            let _ = take_drainer_bounded(&mut st.err_reader, Duration::from_millis(250));
        }
        self.open_processes.release();
    }
}

struct FakeProcessCap {
    pid: i64,
    alive: Cell<bool>,
    killed: Cell<bool>,
    stdin_open: Cell<bool>,
    status: i64,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    out_cursor: Cell<usize>,
    err_cursor: Cell<usize>,
    open_processes: std::sync::Arc<crate::HandleCounter>,
}

impl Drop for FakeProcessCap {
    fn drop(&mut self) {
        self.open_processes.release();
    }
}

enum ProcessCap {
    #[cfg(unix)]
    Real(RealProcessCap),
    Fake(FakeProcessCap),
}

fn valid_program_name(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > 255 {
        return false;
    }
    if bytes == b"." || bytes == b".." {
        return false;
    }
    for &ch in bytes {
        if ch <= 0x20 || ch >= 0x7f || ch == b'/' || ch == b'\\' {
            return false;
        }
    }
    true
}

fn program_allowed(allowed: &Option<Vec<String>>, prog: &str) -> bool {
    if !valid_program_name(prog.as_bytes()) {
        return false;
    }
    match allowed {
        None => true,
        Some(list) => list.iter().any(|p| p == prog),
    }
}

const CMD_ERR_OUTSIDE_FOLDER: u32 = 0;
const CMD_ERR_NOT_PERMITTED: u32 = 1;
const CMD_ERR_TIMED_OUT: u32 = 2;
const CMD_ERR_OUTPUT_TOO_LARGE: u32 = 3;
const CMD_ERR_SPAWN_FAILED: u32 = 4;

fn option_bytes(val: &Value) -> Option<Value> {
    match val {
        Value::ChoiceRef { tag: 1, payload } => Some(Value::Ref(payload.clone())),
        _ => None,
    }
}

fn command_error_tag(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    prefix: &str,
    detail: &str,
) -> Result<Value, HostError> {
    let total = prefix.len().saturating_add(detail.len());
    if (total as u64) > MO_LIMIT_VALUE_BYTES {
        return Err(HostError::OutOfMemory {
            value_bytes_limit: true,
        });
    }
    let mut raw = String::with_capacity(total);
    raw.push_str(prefix);
    raw.push_str(detail);
    let err_tag = find_case_tag(types, result_ty, "Error");
    let err_ty = types.get(result_ty).cases[err_tag as usize].fields[0].ty;
    let err_val = if let Some(path) = raw.strip_prefix("outside_folder:") {
        let v = heap.alloc_text(path.to_owned())?;
        heap.make_case(types, err_ty, CMD_ERR_OUTSIDE_FOLDER, vec![v])?
    } else if let Some(prog) = raw.strip_prefix("not_permitted:") {
        let v = heap.alloc_text(prog.to_owned())?;
        heap.make_case(types, err_ty, CMD_ERR_NOT_PERMITTED, vec![v])?
    } else if raw == "timed_out" {
        heap.make_case(types, err_ty, CMD_ERR_TIMED_OUT, Vec::new())?
    } else if raw == "output_too_large" {
        heap.make_case(types, err_ty, CMD_ERR_OUTPUT_TOO_LARGE, Vec::new())?
    } else {
        let reason = raw.strip_prefix("spawn_failed:").unwrap_or(&raw);
        let v = heap.alloc_text(reason.to_owned())?;
        heap.make_case(types, err_ty, CMD_ERR_SPAWN_FAILED, vec![v])?
    };
    Ok(heap.make_case(types, result_ty, err_tag, vec![err_val])?)
}

fn command_ok_unit(heap: &Heap, types: &TypeTable, result_ty: u32) -> Result<Value, HostError> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    Ok(heap.make_case(types, result_ty, ok_tag, vec![Value::Unit])?)
}

fn command_ok_tuple(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    status: i64,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
) -> Result<Value, HostError> {
    let (Ok(stdout_str), Ok(stderr_str)) = (
        String::from_utf8(stdout_bytes),
        String::from_utf8(stderr_bytes),
    ) else {
        return command_error_tag(
            heap,
            types,
            result_ty,
            "spawn_failed:",
            "command output is not valid UTF-8",
        );
    };
    let stdout = heap.alloc_text(stdout_str)?;
    let stderr = heap.alloc_text(stderr_str)?;
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let out_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    let layout = types
        .find_record_layout(out_ty)
        .ok_or(HostError::Internal {
            reason: "missing record layout for Command.Output",
        })?;
    let rec = heap.construct(types, layout, vec![Value::Int(status), stdout, stderr])?;
    Ok(heap.make_case(types, result_ty, ok_tag, vec![rec])?)
}

fn command_ok_poll_tuple(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
    eof: bool,
    status: i64,
) -> Result<Value, HostError> {
    let stdout = heap.alloc_bytes(stdout_bytes)?;
    let stderr = heap.alloc_bytes(stderr_bytes)?;
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let chunk_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    let status_opt_ty = types.get(chunk_ty).fields[3].ty;
    let status_val = heap.make_option(types, status_opt_ty, eof.then_some(Value::Int(status)))?;
    let layout = types
        .find_record_layout(chunk_ty)
        .ok_or(HostError::Internal {
            reason: "missing record layout for Command.Chunk",
        })?;
    let rec = heap.construct(
        types,
        layout,
        vec![stdout, stderr, Value::Bool(eof), status_val],
    )?;
    Ok(heap.make_case(types, result_ty, ok_tag, vec![rec])?)
}

fn parse_u64_until(bytes: &[u8], pos: &mut usize, sep: u8) -> Option<u64> {
    let start = *pos;
    let mut acc: u64 = 0;
    while *pos < bytes.len() && bytes[*pos] != sep {
        let c = bytes[*pos];
        if !c.is_ascii_digit() {
            return None;
        }
        let d = u64::from(c - b'0');
        acc = acc.checked_mul(10)?.checked_add(d)?;
        *pos += 1;
    }
    if *pos == start || *pos >= bytes.len() || bytes[*pos] != sep {
        return None;
    }
    *pos += 1;
    Some(acc)
}

fn parse_i64_until(bytes: &[u8], pos: &mut usize, sep: u8) -> Option<i64> {
    if *pos >= bytes.len() {
        return None;
    }
    let neg = bytes[*pos] == b'-';
    if neg {
        *pos += 1;
    }
    let mag = parse_u64_until(bytes, pos, sep)?;
    if neg {
        if mag > (i64::MAX as u64) + 1 {
            return None;
        }
        if mag == (i64::MAX as u64) + 1 {
            Some(i64::MIN)
        } else {
            Some(-(mag as i64))
        }
    } else if mag > i64::MAX as u64 {
        None
    } else {
        Some(mag as i64)
    }
}

enum FakeLookup {
    Ok(i64, Vec<u8>, Vec<u8>),
    Err(&'static str, String),
}

fn lookup_fake_reply(
    heap: &Heap,
    types: &TypeTable,
    fake: &FakeCommandCap,
    prog: &str,
    cmd_args_val: &Value,
    stdin: Option<&[u8]>,
) -> Result<FakeLookup, HostError> {
    if fake.forbidden {
        let esc = fake.prefix.as_deref().unwrap_or("");
        return Ok(FakeLookup::Err("outside_folder:", esc.to_string()));
    }
    if !program_allowed(&fake.allowed, prog) {
        return Ok(FakeLookup::Err("not_permitted:", prog.to_string()));
    }
    let cmd_args = cmd_args_val.as_list();
    for a in cmd_args.iter() {
        let ab = a.as_text().as_bytes();
        if ab.len() as u64 > MO_LIMIT_COMMAND_ARG_BYTES || ab.contains(&0) {
            return Ok(FakeLookup::Err(
                "spawn_failed:invalid command argument",
                String::new(),
            ));
        }
    }

    let cwd = fake.prefix.as_deref().unwrap_or("");
    let mut key_bytes = Vec::new();
    key_bytes.extend_from_slice(cwd.len().to_string().as_bytes());
    key_bytes.push(b':');
    key_bytes.extend_from_slice(cwd.as_bytes());
    key_bytes.push(b'\n');
    key_bytes.extend_from_slice(prog.len().to_string().as_bytes());
    key_bytes.push(b':');
    key_bytes.extend_from_slice(prog.as_bytes());
    key_bytes.push(b'\n');
    key_bytes.extend_from_slice(cmd_args.len().to_string().as_bytes());
    key_bytes.push(b'\n');
    for a in cmd_args.iter() {
        let ab = a.as_text().as_bytes();
        key_bytes.extend_from_slice(ab.len().to_string().as_bytes());
        key_bytes.push(b':');
        key_bytes.extend_from_slice(ab);
        key_bytes.push(b'\n');
    }

    if let Some(bytes) = stdin {
        key_bytes.extend_from_slice(bytes.len().to_string().as_bytes());
        key_bytes.push(b':');
        key_bytes.extend_from_slice(bytes);
    }
    let _ = (heap, types);
    let Some(val) = fake.replies.get(&key_bytes).map(Vec::as_slice) else {
        return Ok(FakeLookup::Err(
            "spawn_failed:unexpected command in fake: ",
            prog.to_string(),
        ));
    };

    let mut pos = 0usize;
    let Some(status) = parse_i64_until(val, &mut pos, b':') else {
        return Ok(FakeLookup::Err(
            "spawn_failed:malformed fake command reply",
            String::new(),
        ));
    };
    let Some(out_len) = parse_u64_until(val, &mut pos, b':') else {
        return Ok(FakeLookup::Err(
            "spawn_failed:malformed fake command reply",
            String::new(),
        ));
    };
    let Some(err_len) = parse_u64_until(val, &mut pos, b'\n') else {
        return Ok(FakeLookup::Err(
            "spawn_failed:malformed fake command reply",
            String::new(),
        ));
    };
    if out_len > MO_LIMIT_COMMAND_OUTPUT_BYTES
        || err_len > MO_LIMIT_COMMAND_OUTPUT_BYTES
        || pos + (out_len as usize) + (err_len as usize) != val.len()
    {
        return Ok(FakeLookup::Err(
            "spawn_failed:malformed fake command reply",
            String::new(),
        ));
    }
    let out_slice = val[pos..pos + out_len as usize].to_vec();
    let err_slice = val[pos + out_len as usize..].to_vec();
    Ok(FakeLookup::Ok(status, out_slice, err_slice))
}

#[cfg(unix)]
fn valid_local_bin_dir() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    if !home.starts_with('/') || home.contains(':') {
        return None;
    }
    let path = format!("{home}/.local/bin");
    if path.len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
        return None;
    }
    let st = statat(CWD, path.as_str(), AtFlags::empty()).ok()?;
    if FileType::from_raw_mode(st.st_mode) == FileType::Directory {
        Some(path)
    } else {
        None
    }
}

#[cfg(unix)]
fn is_executable_regular(path: &str) -> bool {
    let Ok(st) = statat(CWD, path, AtFlags::empty()) else {
        return false;
    };
    FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
        && access(path, Access::EXEC_OK).is_ok()
}

#[cfg(unix)]
fn resolve_executable(prog: &str) -> Option<String> {
    if prog == "mo"
        && let Ok(exe) = std::env::current_exe()
    {
        if exe.file_name().and_then(|n| n.to_str()) == Some("mo")
            && let Some(s) = exe.to_str()
            && s.len() < MO_LIMIT_HOST_PATH_SIZE as usize
        {
            return Some(s.to_string());
        }
        if let Some(parent) = exe.parent() {
            let candidate = parent.join("../mo");
            if let Ok(canon) = fs::canonicalize(&candidate)
                && let Some(s) = canon.to_str()
                && s.len() < MO_LIMIT_HOST_PATH_SIZE as usize
                && is_executable_regular(s)
            {
                return Some(s.to_string());
            }
        }
    }

    if let Some(local_bin) = valid_local_bin_dir() {
        let candidate = format!("{local_bin}/{prog}");
        if candidate.len() < MO_LIMIT_HOST_PATH_SIZE as usize && is_executable_regular(&candidate) {
            return Some(candidate);
        }
    }

    const DIRS: [&str; 4] = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"];
    for dir in DIRS {
        let candidate = format!("{dir}/{prog}");
        if candidate.len() < MO_LIMIT_HOST_PATH_SIZE as usize && is_executable_regular(&candidate) {
            return Some(candidate);
        }
    }
    None
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_temp_dir() -> Option<TempDirGuard> {
    let base = match std::env::var("TMPDIR") {
        Ok(v) if !v.is_empty() && v.len() < 512 => v,
        _ => "/tmp".to_string(),
    };
    let mut rng = [0u8; 8];
    for _ in 0..32 {
        if getrandom::fill(&mut rng).is_err() {
            return None;
        }
        let suffix = u64::from_le_bytes(rng);
        let candidate = Path::new(&base).join(format!("mo-cmd-{suffix:016x}"));
        if candidate.to_string_lossy().len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
            return None;
        }
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => return Some(TempDirGuard(candidate)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(unix)]
fn spawn_pipe_drainer<R: Read + Send + 'static>(
    pipe: R,
    budget: HeapBudget,
) -> Result<PipeDrainer, &'static str> {
    let mut pipe = pipe;
    let max_out = MO_LIMIT_COMMAND_OUTPUT_BYTES as usize;
    let shared = Arc::new((
        Mutex::new(PipeDrainInner {
            buf: VecDeque::new(),
            total_bytes: 0,
            eof: false,
            error: None,
            budget,
        }),
        Condvar::new(),
    ));
    let worker_shared = Arc::clone(&shared);
    let builder = std::thread::Builder::new()
        .name("mo-cmd-pipe".to_string())
        .stack_size(256 * 1024);
    let task = move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let (lock, cv) = &*worker_shared;
                    let mut inner = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if inner.error.is_none() {
                        if n > max_out.saturating_sub(inner.total_bytes) {
                            inner.error = Some(PipeError::TooLarge);
                            cv.notify_all();
                        } else if inner.budget.charge(n).is_err() {
                            inner.error = Some(PipeError::Heap);
                            inner.eof = true;
                            cv.notify_all();
                            break;
                        } else {
                            inner.total_bytes += n;
                            inner.buf.extend(&chunk[..n]);
                            cv.notify_all();
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let (lock, cv) = &*worker_shared;
        let mut inner = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.eof = true;
        cv.notify_all();
    };
    let handle = builder
        .spawn(task)
        .map_err(|_| "spawn_failed:could not spawn pipe reader thread")?;
    Ok(PipeDrainer {
        shared,
        handle: Some(handle),
    })
}

#[cfg(unix)]
fn spawn_confined_child(
    resolver: &mut ResolverState,
    root: &RealCommandCap,
    invocation: (&str, &Value),
    cpu_seconds: u64,
    require_confinement: bool,
    execution: (Option<ExecDeadline>, Option<&std::sync::atomic::AtomicBool>),
    piped_stdin: bool,
) -> Result<(Child, TempDirGuard), (&'static str, String)> {
    let (prog, cmd_args_val) = invocation;
    let (deadline, cancel) = execution;
    if root.forbidden {
        let esc = root.prefix.as_deref().unwrap_or("");
        return Err(("outside_folder:", esc.to_string()));
    }
    if root.at_protected_root && !root.pending {
        return Err((
            "outside_folder:",
            "narrow Command with within(...) before running under --data".to_string(),
        ));
    }
    if !program_allowed(&root.allowed, prog) {
        return Err(("not_permitted:", prog.to_string()));
    }

    let resolved_dir_fd: Option<OwnedFd> = if root.pending {
        let rel = root.prefix.as_deref().unwrap_or("");
        if rel.len() >= MO_LIMIT_HOST_PATH_SIZE as usize {
            return Err(("spawn_failed:path too long", String::new()));
        }
        if root.protect_service_stores && is_reserved_service_store_path(rel) {
            return Err(("outside_folder:", rel.to_string()));
        }
        match resolve_checked(
            resolver,
            root.fd.as_fd(),
            rel,
            PathMode::Folder,
            root.protect_service_stores,
        ) {
            Ok(r) => {
                if root.at_protected_root
                    && fstat(root.fd.as_fd())
                        .ok()
                        .is_some_and(|root_st| stat_identity(&root_st) == stat_identity(&r.stat))
                {
                    return Err((
                        "outside_folder:",
                        "narrow Command with within(...) before running under --data".to_string(),
                    ));
                }
                Some(r.fd)
            }
            Err(rerr) if rerr.containment || rerr.status == FileStatus::NotAllowed => {
                return Err(("outside_folder:", rel.to_string()));
            }
            Err(_) => {
                return Err(("spawn_failed:working folder unavailable", String::new()));
            }
        }
    } else {
        None
    };
    let workdir_fd: BorrowedFd<'_> = match resolved_dir_fd.as_ref() {
        Some(fd) => fd.as_fd(),
        None => root.fd.as_fd(),
    };

    let cmd_args = cmd_args_val.as_list();
    let mut arg_strs = Vec::with_capacity(cmd_args.len());
    for value in cmd_args {
        arg_strs.push(value.as_text());
    }
    let Some(exe_path) = resolve_executable(prog) else {
        return Err(("spawn_failed:program not found: ", prog.to_string()));
    };
    let Some(workdir_path) = dir_fd_path(workdir_fd, false) else {
        return Err((
            "spawn_failed:could not resolve working folder",
            String::new(),
        ));
    };
    let Some(tmp_guard) = make_temp_dir() else {
        return Err((
            "spawn_failed:could not create temporary folder",
            String::new(),
        ));
    };
    let Ok(workdir_stat) = fstat(workdir_fd) else {
        return Err((
            "spawn_failed:could not resolve working folder",
            String::new(),
        ));
    };

    let path_env = match valid_local_bin_dir() {
        Some(local_bin) => format!("{local_bin}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"),
        None => "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".to_string(),
    };
    let can_confine = crate::confine::can_confine();
    let trampoline = crate::confine::trampoline_exe();
    if (require_confinement
        || root.loopback != crate::network::LoopbackAccess::Denied
        || !root.profile.paths.is_empty())
        && (!can_confine || trampoline.is_none())
    {
        return Err(("spawn_failed:confinement unavailable", String::new()));
    }

    let mut exec_status = None;
    let mut cmd = if let Some(trampoline) = trampoline {
        let path = tmp_guard.0.join(".mo-exec-status");
        let listener = UnixListener::bind(&path)
            .map_err(|error| ("spawn_failed:exec status socket: ", error.to_string()))?;
        let mut c = Command::new(trampoline);
        #[cfg(target_os = "macos")]
        if can_confine {
            c = crate::confine::seatbelt_command(
                trampoline,
                Path::new(&exe_path),
                [Path::new(&workdir_path), &tmp_guard.0],
                &path,
                &root.loopback,
                &root.profile.paths,
            )
            .map_err(|error| ("spawn_failed:", error))?;
        }
        exec_status = Some((listener, path));
        c.arg(crate::confine::INTERNAL_COMMAND_TRAMPOLINE_ARG)
            .arg("--dev")
            .arg(workdir_stat.st_dev.to_string())
            .arg("--ino")
            .arg(workdir_stat.st_ino.to_string())
            .arg("--workdir")
            .arg(&workdir_path)
            .arg("--tmpdir")
            .arg(&tmp_guard.0)
            .arg("--cpu")
            .arg(cpu_seconds.to_string())
            .arg("--mem")
            .arg(MO_LIMIT_COMMAND_MEMORY.to_string())
            .arg("--ppid")
            .arg(std::process::id().to_string())
            .arg(if can_confine {
                "--confine"
            } else {
                "--no-confine"
            });
        if let Some(deadline) = deadline {
            c.arg("--exec-deadline").arg(deadline.argument());
        }
        match &root.loopback {
            crate::network::LoopbackAccess::Denied => {}
            crate::network::LoopbackAccess::AllPorts => {
                c.arg("--allow-loopback");
            }
            crate::network::LoopbackAccess::Ports(ports) => {
                c.arg("--allow-loopback");
                let csv = ports
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                c.arg("--loopback-ports").arg(csv);
            }
        }
        for path in &root.profile.paths {
            c.arg(if path.writable {
                "--workspace-path"
            } else {
                "--read-path"
            })
            .arg(&path.path)
            .arg(path.device.to_string())
            .arg(path.inode.to_string());
        }
        c.arg("--exe").arg(&exe_path).arg("--").args(&arg_strs);
        c
    } else {
        let mut c = Command::new(&exe_path);
        c.args(&arg_strs);
        c
    };

    cmd.process_group(0)
        .stdin(if piped_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .current_dir(&workdir_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(root.profile.env.iter().map(|(key, value)| (key, value)))
        .env("PATH", &path_env)
        .env("HOME", &workdir_path)
        .env("TMPDIR", &tmp_guard.0)
        .env("LANG", "C.UTF-8")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    if let Some((_, path)) = &exec_status {
        cmd.env(crate::confine::EXEC_STATUS_PATH, path);
    }
    let child = launch_command(cmd, exec_status, deadline, cancel)?;
    Ok((child, tmp_guard))
}

#[cfg(unix)]
fn launch_command(
    mut cmd: Command,
    exec_status: Option<(UnixListener, PathBuf)>,
    deadline: Option<ExecDeadline>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Child, (&'static str, String)> {
    if deadline.is_some_and(|deadline| deadline.remaining().is_none())
        || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    {
        return Err(("timed_out", String::new()));
    }
    let child = cmd
        .spawn()
        .map_err(|_| ("spawn_failed:fork failed", String::new()))?;
    drop(cmd);
    confirm_command_exec(child, exec_status, deadline, cancel)
}

#[cfg(unix)]
fn wait_exec_status(
    socket: &impl AsFd,
    deadline: ExecDeadline,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), (&'static str, String)> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;
    loop {
        let mut timeout = deadline.remaining().ok_or(("timed_out", String::new()))?;
        if let Some(cancel) = cancel {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(("timed_out", String::new()));
            }
            timeout = timeout.min(Timespec {
                tv_sec: 0,
                tv_nsec: 20_000_000,
            });
        }
        let mut fds = [PollFd::new(socket, PollFlags::IN | PollFlags::HUP)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(Errno::INTR) => {}
            Ok(_) => return Ok(()),
            Err(error) => return Err(("spawn_failed:exec status poll: ", error.to_string())),
        }
    }
}

#[cfg(unix)]
fn read_exec_status(
    stream: &mut UnixStream,
    deadline: ExecDeadline,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(), (&'static str, String)> {
    let mut status = [0u8; crate::confine::EXEC_STATUS_BYTES];
    loop {
        wait_exec_status(stream, deadline, cancel)?;
        match stream.read(&mut status) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                return Err((
                    "spawn_failed:",
                    String::from_utf8_lossy(&status[..count]).into_owned(),
                ));
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(("spawn_failed:exec status read: ", error.to_string())),
        }
    }
}

#[cfg(unix)]
fn confirm_command_exec(
    mut child: Child,
    exec_status: Option<(UnixListener, PathBuf)>,
    deadline: Option<ExecDeadline>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Child, (&'static str, String)> {
    let timed_out = || ("timed_out", String::new());
    let confirm_exec = || {
        let Some((listener, path)) = exec_status else {
            return Ok(());
        };
        let timeout = deadline
            .or_else(|| {
                ExecDeadline::after(Duration::from_secs(
                    mo_def::limits::MO_LIMIT_COMMAND_START_SECONDS,
                ))
            })
            .ok_or_else(timed_out)?;
        wait_exec_status(&listener, timeout, cancel)?;
        let (mut stream, _) = listener
            .accept()
            .map_err(|error| ("spawn_failed:exec status accept: ", error.to_string()))?;
        fs::remove_file(&path)
            .map_err(|error| ("spawn_failed:exec status unlink: ", error.to_string()))?;
        stream
            .write_all(&[1])
            .map_err(|error| ("spawn_failed:exec status acknowledge: ", error.to_string()))?;
        read_exec_status(&mut stream, timeout, cancel)
    };
    let result = confirm_exec();
    let result = if deadline.is_some_and(|deadline| deadline.remaining().is_none())
        || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    {
        Err(timed_out())
    } else {
        result
    };
    match result {
        Ok(()) => Ok(child),
        Err(err) => {
            crate::confine::kill_child_tree(child.id());
            let _ = child.wait();
            Err(err)
        }
    }
}

#[cfg(unix)]
pub(crate) fn make_real_command(
    heap: &Heap,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    folder_fd: BorrowedFd<'_>,
    protect_service_stores: bool,
    #[cfg(test)] allow_unconfined: bool,
    ty: u32,
) -> Result<Value, HostError> {
    if u64::from(open_folders.get()) >= MO_LIMIT_OPEN_FOLDERS {
        return Err(HostError::Bug {
            reason: "too many folders open at once",
            detail: None,
        });
    }
    let fd = fcntl_dupfd_cloexec(folder_fd, 0).map_err(|_| HostError::Bug {
        reason: "too many folders open at once",
        detail: None,
    })?;
    open_folders.reserve(
        mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
        "too many folders open at once",
    )?;
    let cap = CommandCap::Real(RealCommandCap {
        fd,
        pending: false,
        forbidden: false,
        protect_service_stores,
        at_protected_root: protect_service_stores,
        #[cfg(test)]
        allow_unconfined,
        prefix: None,
        allowed: None,
        loopback: crate::network::LoopbackAccess::Denied,
        profile: Rc::new(CommandProfile::default()),
        open_folders: std::sync::Arc::clone(open_folders),
    });
    Ok(heap.alloc_capability(Capability::Command, ty, Rc::new(cap))?)
}

#[cfg(unix)]
pub(crate) struct WorkerCommand {
    fd: OwnedFd,
    pending: bool,
    forbidden: bool,
    protect_service_stores: bool,
    at_protected_root: bool,
    #[cfg(test)]
    allow_unconfined: bool,
    prefix: Option<String>,
    allowed: Option<Vec<String>>,
    loopback: crate::network::LoopbackAccess,
    profile: CommandProfile,
}

#[cfg(unix)]
pub(crate) fn worker_seed(cap: &Value) -> Option<WorkerCommand> {
    let CommandCap::Real(real) = crate::downcast_cap::<CommandCap>(cap, "Command capability")
    else {
        return None;
    };
    Some(WorkerCommand {
        fd: fcntl_dupfd_cloexec(&real.fd, 0).ok()?,
        pending: real.pending,
        forbidden: real.forbidden,
        protect_service_stores: real.protect_service_stores,
        at_protected_root: real.at_protected_root,
        #[cfg(test)]
        allow_unconfined: real.allow_unconfined,
        prefix: real.prefix.clone(),
        allowed: real.allowed.clone(),
        loopback: real.loopback.clone(),
        profile: (*real.profile).clone(),
    })
}

#[cfg(unix)]
pub(crate) fn restore_worker(
    heap: &Heap,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    seed: &WorkerCommand,
    ty: u32,
) -> Result<Value, HostError> {
    let fd = fcntl_dupfd_cloexec(&seed.fd, 0).map_err(|_| HostError::Internal {
        reason: "could not duplicate worker command folder",
    })?;
    open_folders.reserve(MO_LIMIT_OPEN_FOLDERS, "too many folders open at once")?;
    let command = CommandCap::Real(RealCommandCap {
        fd,
        pending: seed.pending,
        forbidden: seed.forbidden,
        protect_service_stores: seed.protect_service_stores,
        at_protected_root: seed.at_protected_root,
        #[cfg(test)]
        allow_unconfined: seed.allow_unconfined,
        prefix: seed.prefix.clone(),
        allowed: seed.allowed.clone(),
        loopback: seed.loopback.clone(),
        profile: Rc::new(seed.profile.clone()),
        open_folders: std::sync::Arc::clone(open_folders),
    });
    Ok(heap.alloc_capability(Capability::Command, ty, Rc::new(command))?)
}

pub(crate) fn command_fake(
    heap: &Heap,
    result_ty: u32,
    replies: Value,
) -> Result<Value, HostError> {
    let mut map = std::collections::HashMap::new();
    for (k, v) in replies.as_map().iter() {
        map.insert(k.as_bytes().to_vec(), v.as_bytes().to_vec());
    }
    let cap = CommandCap::Fake(FakeCommandCap {
        replies: Rc::new(map),
        prefix: None,
        forbidden: false,
        allowed: None,
        loopback: crate::network::LoopbackAccess::Denied,
        next_pid: Rc::new(Cell::new(10_000)),
    });
    Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(cap))?)
}

pub(crate) fn fork_fake_command(cap: &Value) -> Option<FakeCommandCap> {
    match crate::downcast_cap::<CommandCap>(cap, "Command capability") {
        CommandCap::Fake(fake) => Some(fake.clone()),
        #[cfg(unix)]
        CommandCap::Real(_) => None,
    }
}

pub(crate) fn restore_fake_command(
    heap: &Heap,
    ty: u32,
    fake: &FakeCommandCap,
) -> Result<Value, HostError> {
    Ok(heap.alloc_capability(
        Capability::Command,
        ty,
        Rc::new(CommandCap::Fake(fake.clone())),
    )?)
}

fn command_allow_loopback(
    heap: &Heap,
    _open_folders: &std::sync::Arc<crate::HandleCounter>,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    let cap = crate::downcast_cap::<CommandCap>(&args[0], "Command capability");
    let loopback = crate::network::network_loopback_access(
        &args[1],
        #[cfg(unix)]
        matches!(cap, CommandCap::Real(_)),
        #[cfg(not(unix))]
        false,
    );
    match cap {
        CommandCap::Fake(f) => {
            let new_cap = CommandCap::Fake(FakeCommandCap {
                replies: f.replies.clone(),
                prefix: f.prefix.clone(),
                forbidden: f.forbidden,
                allowed: f.allowed.clone(),
                loopback,
                next_pid: Rc::clone(&f.next_pid),
            });
            Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(new_cap))?)
        }
        #[cfg(unix)]
        CommandCap::Real(r) => {
            let open_folders = _open_folders;
            if u64::from(open_folders.get()) >= MO_LIMIT_OPEN_FOLDERS {
                return Err(HostError::Bug {
                    reason: "too many folders open at once",
                    detail: None,
                });
            }
            let fd = fcntl_dupfd_cloexec(&r.fd, 0).map_err(|_| HostError::Bug {
                reason: "too many folders open at once",
                detail: None,
            })?;
            open_folders.reserve(
                mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
                "too many folders open at once",
            )?;
            let new_cap = CommandCap::Real(RealCommandCap {
                fd,
                pending: r.pending,
                forbidden: r.forbidden,
                protect_service_stores: r.protect_service_stores,
                at_protected_root: r.at_protected_root,
                #[cfg(test)]
                allow_unconfined: r.allow_unconfined,
                prefix: r.prefix.clone(),
                allowed: r.allowed.clone(),
                loopback,
                profile: Rc::clone(&r.profile),
                open_folders: std::sync::Arc::clone(open_folders),
            });
            Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(new_cap))?)
        }
    }
}

fn command_allow_programs(
    heap: &Heap,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    let cap = crate::downcast_cap::<CommandCap>(&args[0], "Command capability");
    let existing = match cap {
        #[cfg(unix)]
        CommandCap::Real(r) => &r.allowed,
        CommandCap::Fake(f) => &f.allowed,
    };

    let mut next_allowed: Vec<String> = Vec::new();
    for item in args[1].as_list().iter() {
        let s = item.as_text();
        if !valid_program_name(s.as_bytes()) {
            continue;
        }
        if let Some(prev) = existing
            && !prev.iter().any(|p| p == s)
        {
            continue;
        }
        if !next_allowed.iter().any(|p| p == s) {
            next_allowed.push(s.to_string());
        }
    }

    match cap {
        CommandCap::Fake(f) => {
            let new_cap = CommandCap::Fake(FakeCommandCap {
                replies: f.replies.clone(),
                prefix: f.prefix.clone(),
                forbidden: f.forbidden,
                allowed: Some(next_allowed),
                loopback: f.loopback.clone(),
                next_pid: Rc::clone(&f.next_pid),
            });
            Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(new_cap))?)
        }
        #[cfg(unix)]
        CommandCap::Real(r) => {
            if u64::from(open_folders.get()) >= MO_LIMIT_OPEN_FOLDERS {
                return Err(HostError::Bug {
                    reason: "too many folders open at once",
                    detail: None,
                });
            }
            let fd = fcntl_dupfd_cloexec(&r.fd, 0).map_err(|_| HostError::Bug {
                reason: "too many folders open at once",
                detail: None,
            })?;
            open_folders.reserve(
                mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
                "too many folders open at once",
            )?;
            let new_cap = CommandCap::Real(RealCommandCap {
                fd,
                pending: r.pending,
                forbidden: r.forbidden,
                protect_service_stores: r.protect_service_stores,
                at_protected_root: r.at_protected_root,
                #[cfg(test)]
                allow_unconfined: r.allow_unconfined,
                prefix: r.prefix.clone(),
                allowed: Some(next_allowed),
                loopback: r.loopback.clone(),
                profile: Rc::clone(&r.profile),
                open_folders: std::sync::Arc::clone(open_folders),
            });
            Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(new_cap))?)
        }
    }
}

fn command_within_fake(
    heap: &Heap,
    orig: &FakeCommandCap,
    result_ty: u32,
    raw: &str,
) -> Result<Value, HostError> {
    if orig.forbidden {
        let new_cap = CommandCap::Fake(FakeCommandCap {
            replies: orig.replies.clone(),
            prefix: orig.prefix.clone(),
            forbidden: true,
            allowed: orig.allowed.clone(),
            loopback: orig.loopback.clone(),
            next_pid: Rc::clone(&orig.next_pid),
        });
        return Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(new_cap))?);
    }
    let Ok(norm) = normalize_path(raw.as_bytes()) else {
        let new_cap = CommandCap::Fake(FakeCommandCap {
            replies: orig.replies.clone(),
            prefix: Some(raw.to_string()),
            forbidden: true,
            allowed: orig.allowed.clone(),
            loopback: orig.loopback.clone(),
            next_pid: Rc::clone(&orig.next_pid),
        });
        return Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(new_cap))?);
    };
    let joined = match &orig.prefix {
        Some(prev) if !prev.is_empty() => join_path(prev, &norm),
        _ => norm,
    };
    let prefix = if joined.is_empty() {
        None
    } else {
        Some(joined)
    };
    let new_cap = CommandCap::Fake(FakeCommandCap {
        replies: orig.replies.clone(),
        prefix,
        forbidden: false,
        allowed: orig.allowed.clone(),
        loopback: orig.loopback.clone(),
        next_pid: Rc::clone(&orig.next_pid),
    });
    Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(new_cap))?)
}

#[cfg(unix)]
fn command_within_real(
    heap: &Heap,
    resolver: &mut ResolverState,
    open_folders: &std::sync::Arc<crate::HandleCounter>,
    orig: &RealCommandCap,
    result_ty: u32,
    raw: &str,
) -> Result<Value, HostError> {
    if u64::from(open_folders.get()) >= MO_LIMIT_OPEN_FOLDERS {
        return Err(HostError::Bug {
            reason: "too many folders open at once",
            detail: None,
        });
    }
    let dup_orig = || {
        fcntl_dupfd_cloexec(&orig.fd, 0).map_err(|_| HostError::Bug {
            reason: "too many folders open at once",
            detail: None,
        })
    };
    let make_cap = |fd: OwnedFd,
                    pending: bool,
                    forbidden: bool,
                    protect_service_stores: bool,
                    at_protected_root: bool,
                    prefix: Option<String>|
     -> Result<Value, HostError> {
        open_folders.reserve(
            mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
            "too many folders open at once",
        )?;
        let cap = CommandCap::Real(RealCommandCap {
            fd,
            pending,
            forbidden,
            protect_service_stores,
            at_protected_root,
            #[cfg(test)]
            allow_unconfined: orig.allow_unconfined,
            prefix,
            allowed: orig.allowed.clone(),
            loopback: orig.loopback.clone(),
            profile: Rc::clone(&orig.profile),
            open_folders: std::sync::Arc::clone(open_folders),
        });
        Ok(heap.alloc_capability(Capability::Command, result_ty, Rc::new(cap))?)
    };

    if orig.forbidden {
        return make_cap(
            dup_orig()?,
            false,
            true,
            orig.protect_service_stores,
            orig.at_protected_root,
            orig.prefix.clone(),
        );
    }

    let Ok(norm) = normalize_path(raw.as_bytes()) else {
        return make_cap(
            dup_orig()?,
            false,
            true,
            orig.protect_service_stores,
            orig.at_protected_root,
            Some(raw.to_string()),
        );
    };
    let joined = if orig.pending {
        match &orig.prefix {
            Some(prev) if !prev.is_empty() => join_path(prev, &norm),
            _ => norm,
        }
    } else {
        norm
    };

    if joined.is_empty() {
        return make_cap(
            dup_orig()?,
            false,
            false,
            orig.protect_service_stores,
            orig.at_protected_root,
            None,
        );
    }

    if orig.protect_service_stores && is_reserved_service_store_path(&joined) {
        return make_cap(
            dup_orig()?,
            false,
            true,
            orig.protect_service_stores,
            orig.at_protected_root,
            Some(raw.to_string()),
        );
    }

    if joined.len() < MO_LIMIT_HOST_PATH_SIZE as usize {
        match resolve_checked(
            resolver,
            orig.fd.as_fd(),
            &joined,
            PathMode::Folder,
            orig.protect_service_stores,
        ) {
            Ok(resolved) => {
                let stayed_at_root = orig.at_protected_root
                    && fstat(orig.fd.as_fd()).ok().is_some_and(|root_st| {
                        stat_identity(&root_st) == stat_identity(&resolved.stat)
                    });
                return make_cap(
                    resolved.fd,
                    false,
                    false,
                    stayed_at_root,
                    stayed_at_root,
                    None,
                );
            }
            Err(rerr) if rerr.containment => {
                return make_cap(
                    dup_orig()?,
                    false,
                    true,
                    orig.protect_service_stores,
                    orig.at_protected_root,
                    Some(raw.to_string()),
                );
            }
            Err(_) => {}
        }
    }

    make_cap(
        dup_orig()?,
        true,
        false,
        orig.protect_service_stores,
        orig.at_protected_root,
        Some(joined),
    )
}

fn command_run_fake(
    heap: &Heap,
    types: &TypeTable,
    fake: &FakeCommandCap,
    result_ty: u32,
    args: &[Value],
    stdin: Option<&[u8]>,
) -> Result<Value, HostError> {
    let prog = args[1].as_text();
    match lookup_fake_reply(heap, types, fake, prog, &args[2], stdin)? {
        FakeLookup::Ok(status, out_slice, err_slice) => {
            command_ok_tuple(heap, types, result_ty, status, out_slice, err_slice)
        }
        FakeLookup::Err(prefix, detail) => {
            command_error_tag(heap, types, result_ty, prefix, &detail)
        }
    }
}

fn command_spawn_fake(
    heap: &Heap,
    types: &TypeTable,
    fake: &FakeCommandCap,
    open_processes: &std::sync::Arc<crate::HandleCounter>,
    result_ty: u32,
    args: &[Value],
    stdin: Option<&[u8]>,
) -> Result<Value, HostError> {
    let prog = args[1].as_text();
    match lookup_fake_reply(heap, types, fake, prog, &args[2], stdin)? {
        FakeLookup::Err(prefix, detail) => {
            command_error_tag(heap, types, result_ty, prefix, &detail)
        }
        FakeLookup::Ok(status, stdout, stderr) => {
            let pid = fake.next_pid.get();
            fake.next_pid.set(pid + 1);
            let ok_tag = find_case_tag(types, result_ty, "Ok");
            let proc_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
            open_processes.reserve(
                mo_def::limits::MO_LIMIT_OPEN_PROCESSES,
                "too many processes open at once",
            )?;
            let proc_cap = ProcessCap::Fake(FakeProcessCap {
                pid,
                alive: Cell::new(true),
                killed: Cell::new(false),
                stdin_open: Cell::new(stdin.is_some()),
                status,
                stdout,
                stderr,
                out_cursor: Cell::new(0),
                err_cursor: Cell::new(0),
                open_processes: std::sync::Arc::clone(open_processes),
            });
            let proc_val =
                heap.alloc_capability(Capability::Process, proc_ty, Rc::new(proc_cap))?;
            Ok(heap.make_case(types, result_ty, ok_tag, vec![proc_val])?)
        }
    }
}

#[cfg(unix)]
fn command_spawn_real(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    controls: (
        &std::sync::Arc<crate::HandleCounter>,
        Option<&std::sync::atomic::AtomicBool>,
    ),
    root: &RealCommandCap,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    let (open_processes, cancel) = controls;
    let prog = args[1].as_text();
    let stdin_val = option_bytes(&args[3]);
    let stdin = stdin_val.as_ref().map(Value::as_bytes);
    let cpu_seconds = ((MO_LIMIT_COMMAND_DURATION_US as u64) / 1_000_000).saturating_add(1);
    let reservation = crate::HandleReservation::acquire(
        open_processes,
        MO_LIMIT_OPEN_PROCESSES,
        "too many processes open at once",
    )?;
    let (mut child, tmp_guard) = match spawn_confined_child(
        resolver,
        root,
        (prog, &args[2]),
        cpu_seconds,
        true,
        (None, cancel),
        stdin.is_some(),
    ) {
        Ok(pair) => pair,
        Err((prefix, detail)) => {
            return command_error_tag(heap, types, result_ty, prefix, &detail);
        }
    };

    let raw_pid = child.id();
    let pid = i64::from(raw_pid);
    let out_reader = match child.stdout.take() {
        Some(p) => match spawn_pipe_drainer(p, heap.budget().clone()) {
            Ok(d) => Some(d),
            Err(tag) => {
                crate::confine::kill_child_tree(raw_pid);
                let _ = child.kill();
                let _ = child.wait();
                return command_error_tag(heap, types, result_ty, tag, "");
            }
        },
        None => None,
    };
    let err_reader = match child.stderr.take() {
        Some(p) => match spawn_pipe_drainer(p, heap.budget().clone()) {
            Ok(d) => Some(d),
            Err(tag) => {
                crate::confine::kill_child_tree(raw_pid);
                let _ = child.kill();
                let _ = child.wait();
                return command_error_tag(heap, types, result_ty, tag, "");
            }
        },
        None => None,
    };

    if let Some(bytes) = stdin
        && let Some(pipe) = child.stdin.as_mut()
    {
        let deadline = ExecDeadline::after(Duration::from_secs(
            mo_def::limits::MO_LIMIT_COMMAND_START_SECONDS,
        ));
        let wrote = deadline
            .and_then(|deadline| write_child_stdin(pipe, bytes, deadline, cancel).ok())
            .unwrap_or(0);
        if wrote != bytes.len() {
            crate::confine::kill_child_tree(raw_pid);
            let _ = child.wait();
            return command_error_tag(
                heap,
                types,
                result_ty,
                "spawn_failed:initial stdin incomplete",
                "",
            );
        }
    }

    let proc_cap = ProcessCap::Real(RealProcessCap {
        state: RefCell::new(Some(RealProcessState {
            pid,
            raw_pid,
            child,
            reaped: false,
            exit_status: None,
            out_reader,
            err_reader,
            captured: None,
            poll_done: None,
            _tmp_guard: tmp_guard,
        })),
        open_processes: reservation.retain(),
    });

    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let proc_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    let proc_val = heap.alloc_capability(Capability::Process, proc_ty, Rc::new(proc_cap))?;
    Ok(heap.make_case(types, result_ty, ok_tag, vec![proc_val])?)
}

#[cfg(unix)]
fn command_run_real(
    heap: &Heap,
    types: &TypeTable,
    resolver: &mut ResolverState,
    root: &RealCommandCap,
    result_ty: u32,
    args: &[Value],
    deadline_input: (i64, Option<&std::sync::atomic::AtomicBool>),
) -> Result<Value, HostError> {
    let (timeout_us, cancel) = deadline_input;
    let prog = args[1].as_text();
    let stdin_val = option_bytes(&args[3]);
    let stdin = stdin_val.as_ref().map(Value::as_bytes);
    let deadline = ExecDeadline::after(Duration::from_micros(timeout_us as u64)).ok_or(
        HostError::Internal {
            reason: "command deadline overflowed",
        },
    )?;
    let cpu_seconds = ((timeout_us as u64).saturating_add(999_999) / 1_000_000).saturating_add(1);

    #[cfg(test)]
    let require_confinement = !root.allow_unconfined;
    #[cfg(not(test))]
    let require_confinement = true;
    let (mut child, tmp_guard) = match spawn_confined_child(
        resolver,
        root,
        (prog, &args[2]),
        cpu_seconds,
        require_confinement,
        (Some(deadline), cancel),
        stdin.is_some(),
    ) {
        Ok(pair) => pair,
        Err((prefix, detail)) => {
            return command_error_tag(heap, types, result_ty, prefix, &detail);
        }
    };

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let mut in_pipe = child.stdin.take();
    let mut pending = stdin.unwrap_or_default();
    if pending.is_empty() {
        in_pipe.take();
    }
    if let Some(ref pipe) = in_pipe
        && fcntl_setfl(pipe, OFlags::NONBLOCK).is_err()
    {
        crate::confine::kill_child_tree(child.id());
        let _ = child.wait();
        return command_error_tag(
            heap,
            types,
            result_ty,
            "spawn_failed:stdin is unavailable",
            "",
        );
    }
    if let Some(ref p) = out_pipe {
        let _ = fcntl_setfl(p.as_fd(), OFlags::NONBLOCK);
    }
    if let Some(ref p) = err_pipe {
        let _ = fcntl_setfl(p.as_fd(), OFlags::NONBLOCK);
    }

    let mut io_scratch = ScratchGuard::new(heap.budget());
    let mut out_buf: Vec<u8> = Vec::new();
    let mut err_buf: Vec<u8> = Vec::new();
    let mut exit_status = None;
    let mut timed_out = false;
    let mut too_large = false;
    let mut oom = false;
    let max_out = MO_LIMIT_COMMAND_OUTPUT_BYTES as usize;

    let mut leader_exited = false;
    while out_pipe.is_some() || err_pipe.is_some() || in_pipe.is_some() || !leader_exited {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            timed_out = true;
            break;
        }
        let Some(rem) = deadline.remaining() else {
            timed_out = true;
            break;
        };

        if out_pipe.is_some() || err_pipe.is_some() || in_pipe.is_some() {
            let ts = rem.min(rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 20_000_000,
            });

            let mut poll_ready = [false; 3];
            {
                let mut pfds = Vec::with_capacity(3);
                let mut indices = Vec::with_capacity(3);
                if let Some(ref p) = out_pipe {
                    pfds.push(rustix::event::PollFd::new(p, rustix::event::PollFlags::IN));
                    indices.push(0usize);
                }
                if let Some(ref p) = err_pipe {
                    pfds.push(rustix::event::PollFd::new(p, rustix::event::PollFlags::IN));
                    indices.push(1usize);
                }
                if let Some(ref p) = in_pipe {
                    pfds.push(rustix::event::PollFd::new(p, rustix::event::PollFlags::OUT));
                    indices.push(2usize);
                }
                match rustix::event::poll(&mut pfds, Some(&ts)) {
                    Ok(_) => {
                        for (pfd, idx) in pfds.iter().zip(indices) {
                            let rev = pfd.revents();
                            if rev.intersects(
                                rustix::event::PollFlags::IN
                                    | rustix::event::PollFlags::OUT
                                    | rustix::event::PollFlags::HUP
                                    | rustix::event::PollFlags::ERR,
                            ) {
                                poll_ready[idx] = true;
                            }
                        }
                    }
                    Err(rustix::io::Errno::INTR) => {}
                    Err(_) => break,
                }
            }

            fn drain_pipe<R: Read>(
                pipe_opt: &mut Option<R>,
                buf: &mut Vec<u8>,
                max_out: usize,
                io_scratch: &mut ScratchGuard<'_>,
            ) -> (bool, bool) {
                let mut hit_large = false;
                let mut hit_oom = false;
                let mut close_pipe = false;
                let mut chunk = [0u8; 8192];
                if let Some(pipe) = pipe_opt.as_mut() {
                    loop {
                        match pipe.read(&mut chunk) {
                            Ok(0) => {
                                close_pipe = true;
                                break;
                            }
                            Ok(n) => {
                                if n > max_out - buf.len() {
                                    hit_large = true;
                                    break;
                                }
                                if io_scratch.charge(n).is_err() {
                                    hit_oom = true;
                                    break;
                                }
                                buf.extend_from_slice(&chunk[..n]);
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                            Err(_) => {
                                close_pipe = true;
                                break;
                            }
                        }
                    }
                }
                if close_pipe {
                    *pipe_opt = None;
                }
                (hit_large, hit_oom)
            }

            if poll_ready[0] {
                let (l, o) = drain_pipe(&mut out_pipe, &mut out_buf, max_out, &mut io_scratch);
                too_large |= l;
                oom |= o;
            }
            if !too_large && !oom && poll_ready[1] {
                let (l, o) = drain_pipe(&mut err_pipe, &mut err_buf, max_out, &mut io_scratch);
                too_large |= l;
                oom |= o;
            }
            if poll_ready[2]
                && let Some(pipe) = in_pipe.as_mut()
            {
                match pipe.write(pending) {
                    Ok(0) => {
                        in_pipe.take();
                    }
                    Ok(count) => {
                        pending = &pending[count..];
                        if pending.is_empty() {
                            in_pipe.take();
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::WouldBlock | ErrorKind::Interrupted
                        ) => {}
                    Err(_) => {
                        in_pipe.take();
                    }
                }
            }
            if too_large || oom {
                break;
            }
        }

        if !leader_exited {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                leader_exited = child_exited_nowait(&child);
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                exit_status = child.try_wait().ok().flatten();
                leader_exited = exit_status.is_some();
            }
            if !leader_exited && out_pipe.is_none() && err_pipe.is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    if exit_status.is_none() {
        crate::confine::kill_child_tree(child.id());
        let _ = child.kill();
        exit_status = child.wait().ok();
    }
    drop(out_pipe);
    drop(err_pipe);
    drop(in_pipe);
    drop(tmp_guard);

    if oom {
        drop(io_scratch);
        return Err(HostError::OutOfMemory {
            value_bytes_limit: false,
        });
    }
    if too_large {
        drop(io_scratch);
        return command_error_tag(heap, types, result_ty, "output_too_large", "");
    }
    let Some(st) = exit_status else {
        drop(io_scratch);
        return command_error_tag(heap, types, result_ty, "spawn_failed:child wait failed", "");
    };
    if timed_out || st.signal() == Some(24) {
        drop(io_scratch);
        return command_error_tag(heap, types, result_ty, "timed_out", "");
    }
    let exit_code = match st.code() {
        Some(c) => i64::from(c),
        None => 128 + i64::from(st.signal().unwrap_or(0)),
    };
    drop(io_scratch);
    command_ok_tuple(heap, types, result_ty, exit_code, out_buf, err_buf)
}

#[cfg(unix)]
fn drainer_status(drainer: &Option<PipeDrainer>) -> (bool, bool) {
    let Some(d) = drainer else {
        return (true, false);
    };
    let inner = d
        .shared
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (inner.eof, matches!(inner.error, Some(PipeError::Heap)))
}

#[cfg(unix)]
fn wait_drainer_briefly(drainer: &Option<PipeDrainer>, step: Duration) {
    let Some(d) = drainer else {
        return;
    };
    let (lock, cv) = &*d.shared;
    let guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !guard.eof {
        let _ = cv.wait_timeout(guard, step);
    }
}

#[cfg(unix)]
fn exit_code_from_status(es: ExitStatus) -> i64 {
    match es.code() {
        Some(c) => i64::from(c),
        None => 128 + i64::from(es.signal().unwrap_or(0)),
    }
}

#[cfg(unix)]
fn process_wait_real(
    heap: &Heap,
    types: &TypeTable,
    proc_cap: &RealProcessCap,
    result_ty: u32,
    timeout_us: i64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Value, HostError> {
    let mut st_opt = proc_cap.state.borrow_mut();
    let Some(st) = st_opt.as_mut() else {
        return Err(HostError::Internal {
            reason: "command process state missing",
        });
    };
    if let Some(ref cached) = st.captured {
        return match cached {
            Ok((code, out_b, err_b)) => {
                command_ok_tuple(heap, types, result_ty, *code, out_b.clone(), err_b.clone())
            }
            Err(tag) => command_error_tag(heap, types, result_ty, tag, ""),
        };
    }

    let deadline = Instant::now() + Duration::from_micros(timeout_us as u64);
    let mut timed_out = false;
    loop {
        let exited = st.reaped || child_exited_nowait(&st.child);
        let (out_done, out_oom) = drainer_status(&st.out_reader);
        let (err_done, err_oom) = drainer_status(&st.err_reader);
        if out_oom || err_oom || (exited && out_done && err_done) {
            break;
        }
        let now = Instant::now();
        if now >= deadline
            || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            timed_out = true;
            break;
        }
        let step = (deadline - now).min(Duration::from_millis(5));
        if !out_done {
            wait_drainer_briefly(&st.out_reader, step);
        } else if !err_done {
            wait_drainer_briefly(&st.err_reader, step);
        } else {
            std::thread::sleep(step.min(Duration::from_millis(2)));
        }
    }

    reap_and_kill_tree(st);

    let stdout = take_drainer_bounded(&mut st.out_reader, Duration::from_millis(250));
    let stderr = take_drainer_bounded(&mut st.err_reader, Duration::from_millis(250));
    if matches!(stdout, Err(PipeError::Heap)) || matches!(stderr, Err(PipeError::Heap)) {
        return Err(HostError::OutOfMemory {
            value_bytes_limit: false,
        });
    }

    if timed_out {
        st.captured = Some(Err("timed_out"));
        return command_error_tag(heap, types, result_ty, "timed_out", "");
    }
    let (Ok(stdout), Ok(stderr)) = (stdout, stderr) else {
        st.captured = Some(Err("output_too_large"));
        return command_error_tag(heap, types, result_ty, "output_too_large", "");
    };
    let Some(es) = st.exit_status else {
        st.captured = Some(Err("spawn_failed:child wait failed"));
        return command_error_tag(heap, types, result_ty, "spawn_failed:child wait failed", "");
    };
    if es.signal() == Some(24) {
        st.captured = Some(Err("timed_out"));
        return command_error_tag(heap, types, result_ty, "timed_out", "");
    }
    let exit_code = exit_code_from_status(es);
    let out_vec = stdout.unwrap_or_default();
    let err_vec = stderr.unwrap_or_default();
    let value = command_ok_tuple(
        heap,
        types,
        result_ty,
        exit_code,
        out_vec.clone(),
        err_vec.clone(),
    )?;
    st.captured = Some(Ok((exit_code, out_vec, err_vec)));
    Ok(value)
}

#[cfg(unix)]
fn process_poll_real(
    heap: &Heap,
    types: &TypeTable,
    proc_cap: &RealProcessCap,
    result_ty: u32,
    max_bytes: usize,
) -> Result<Value, HostError> {
    let mut st_opt = proc_cap.state.borrow_mut();
    let Some(st) = st_opt.as_mut() else {
        return Err(HostError::Internal {
            reason: "command process state missing",
        });
    };
    if let Some(ref cached) = st.poll_done {
        return match cached {
            Ok(code) => {
                command_ok_poll_tuple(heap, types, result_ty, Vec::new(), Vec::new(), true, *code)
            }
            Err(tag) => command_error_tag(heap, types, result_ty, tag, ""),
        };
    }
    if let Some(ref cached) = st.captured {
        return match cached {
            Ok(_) => {
                let code = st.exit_status.map_or(0, exit_code_from_status);
                command_ok_poll_tuple(heap, types, result_ty, Vec::new(), Vec::new(), true, code)
            }
            Err(tag) => command_error_tag(heap, types, result_ty, tag, ""),
        };
    }

    if !st.reaped
        && let Ok(Some(es)) = st.child.try_wait()
    {
        st.exit_status = Some(es);
        st.reaped = true;
    }

    let out_res = poll_drainer_chunk(&st.out_reader, max_bytes);
    let err_res = poll_drainer_chunk(&st.err_reader, max_bytes);
    if matches!(out_res, Err(PipeError::Heap)) || matches!(err_res, Err(PipeError::Heap)) {
        return Err(HostError::OutOfMemory {
            value_bytes_limit: false,
        });
    }
    let (Ok((out_bytes, out_done)), Ok((err_bytes, err_done))) = (out_res, err_res) else {
        st.poll_done = Some(Err("output_too_large"));
        reap_and_kill_tree(st);
        return command_error_tag(heap, types, result_ty, "output_too_large", "");
    };

    let done = st.reaped && out_done && err_done;
    if done {
        let _ = take_drainer_bounded(&mut st.out_reader, Duration::from_millis(250));
        let _ = take_drainer_bounded(&mut st.err_reader, Duration::from_millis(250));
        let Some(es) = st.exit_status else {
            st.poll_done = Some(Err("spawn_failed:child wait failed"));
            return command_error_tag(heap, types, result_ty, "spawn_failed:child wait failed", "");
        };
        if es.signal() == Some(24) {
            st.poll_done = Some(Err("timed_out"));
            return command_error_tag(heap, types, result_ty, "timed_out", "");
        }
        let exit_code = exit_code_from_status(es);
        st.poll_done = Some(Ok(exit_code));
        return command_ok_poll_tuple(
            heap, types, result_ty, out_bytes, err_bytes, true, exit_code,
        );
    }

    command_ok_poll_tuple(heap, types, result_ty, out_bytes, err_bytes, false, -1)
}

#[cfg(unix)]
fn write_child_stdin(
    pipe: &mut std::process::ChildStdin,
    bytes: &[u8],
    deadline: ExecDeadline,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> std::io::Result<usize> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;

    fcntl_setfl(&*pipe, OFlags::NONBLOCK)?;
    let mut sent = 0;
    while sent < bytes.len() {
        let Some(mut remaining) = deadline.remaining() else {
            break;
        };
        if let Some(cancel) = cancel {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            remaining = remaining.min(Timespec {
                tv_sec: 0,
                tv_nsec: 20_000_000,
            });
        }
        let mut fds = [PollFd::new(pipe, PollFlags::OUT)];
        match poll(&mut fds, Some(&remaining)) {
            Ok(0) | Err(Errno::INTR) => continue,
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
        match pipe.write(&bytes[sent..]) {
            Ok(0) => break,
            Ok(count) => sent += count,
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) if sent == 0 => return Err(error),
            Err(_) => break,
        }
    }
    Ok(sent)
}

#[cfg(unix)]
fn extra_command_path(
    resolver: &mut ResolverState,
    root: BorrowedFd<'_>,
    input: &str,
    writable: bool,
    protect_service_stores: bool,
) -> Option<crate::confine::CommandPath> {
    let relative = normalize_path(input.as_bytes()).ok()?;
    if protect_service_stores && (relative.is_empty() || is_reserved_service_store_path(&relative))
    {
        return None;
    }
    let resolved = resolve_checked(
        resolver,
        root,
        &relative,
        PathMode::Folder,
        protect_service_stores,
    )
    .or_else(|_| {
        resolve_checked(
            resolver,
            root,
            &relative,
            PathMode::Read,
            protect_service_stores,
        )
    })
    .ok()?;
    if protect_service_stores {
        let protected = ProtectedStoreIds::collect(root);
        if protected.is_root_stat(&resolved.stat) || protected.fd_is_protected(resolved.fd.as_fd())
        {
            return None;
        }
    }
    let path = dir_fd_path(resolved.fd.as_fd(), true)?;
    Some(crate::confine::CommandPath {
        path: PathBuf::from(path),
        device: i128::from(resolved.stat.st_dev),
        inode: i128::from(resolved.stat.st_ino),
        writable,
    })
}

fn collect_command_env(entries: &Value) -> Option<Vec<(String, String)>> {
    let mut env = Vec::new();
    let mut bytes = 0usize;
    for (key, value) in entries.as_map().iter() {
        let key = key.as_text();
        let value = value.as_text();
        let upper = key.to_ascii_uppercase();
        if key.is_empty()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || value.as_bytes().contains(&0)
            || upper.starts_with("LD_")
            || upper.starts_with("DYLD_")
            || upper.starts_with("MO_")
            || upper.starts_with("PYTHON")
            || upper.starts_with("GIT_CONFIG")
            || upper.starts_with("GIT_SSH")
            || matches!(
                upper.as_str(),
                "PATH"
                    | "TMPDIR"
                    | "HOME"
                    | "LANG"
                    | "BASH_ENV"
                    | "ENV"
                    | "GCONV_PATH"
                    | "LOCPATH"
                    | "GLIBC_TUNABLES"
                    | "LIBPATH"
                    | "SHLIB_PATH"
                    | "NODE_OPTIONS"
                    | "NODE_PATH"
                    | "RUBYOPT"
                    | "RUBYLIB"
                    | "PERL5OPT"
                    | "PERL5LIB"
                    | "JAVA_TOOL_OPTIONS"
                    | "_JAVA_OPTIONS"
                    | "GIT_EXEC_PATH"
                    | "GIT_TEMPLATE_DIR"
                    | "GIT_EXTERNAL_DIFF"
                    | "HTTP_PROXY"
                    | "HTTPS_PROXY"
                    | "ALL_PROXY"
                    | "NO_PROXY"
                    | "SSL_CERT_FILE"
                    | "SSL_CERT_DIR"
                    | "CURL_CA_BUNDLE"
                    | "REQUESTS_CA_BUNDLE"
                    | "IFS"
                    | "CDPATH"
                    | "ZDOTDIR"
                    | "PROMPT_COMMAND"
            )
        {
            return None;
        }
        bytes = bytes.saturating_add(key.len() + value.len() + 2);
        if bytes as u64 > mo_def::limits::MO_LIMIT_COMMAND_ENV_BYTES {
            return None;
        }
        env.push((key.to_owned(), value.to_owned()));
    }
    Some(env)
}

#[cfg(unix)]
fn set_command_profile(
    root: &RealCommandCap,
    profile: CommandProfile,
) -> Result<CommandCap, HostError> {
    if u64::from(root.open_folders.get()) >= MO_LIMIT_OPEN_FOLDERS {
        return Err(HostError::Bug {
            reason: "too many folders open at once",
            detail: None,
        });
    }
    let fd = fcntl_dupfd_cloexec(&root.fd, 0).map_err(|_| HostError::Bug {
        reason: "too many folders open at once",
        detail: None,
    })?;
    root.open_folders.reserve(
        mo_def::limits::MO_LIMIT_OPEN_FOLDERS,
        "too many folders open at once",
    )?;
    Ok(CommandCap::Real(RealCommandCap {
        fd,
        pending: root.pending,
        forbidden: root.forbidden,
        protect_service_stores: root.protect_service_stores,
        at_protected_root: root.at_protected_root,
        #[cfg(test)]
        allow_unconfined: root.allow_unconfined,
        prefix: root.prefix.clone(),
        allowed: root.allowed.clone(),
        loopback: root.loopback.clone(),
        profile: Rc::new(profile),
        open_folders: std::sync::Arc::clone(&root.open_folders),
    }))
}

fn command_arguments_error(values: &Value) -> Option<&'static str> {
    let mut bytes = 0usize;
    for value in values.as_list() {
        let text = value.as_text();
        if text.as_bytes().contains(&0) || text.len() as u64 > MO_LIMIT_COMMAND_ARG_BYTES {
            return Some("spawn_failed:invalid command argument");
        }
        bytes = bytes.saturating_add(text.len() + 1);
        if bytes as u64 > mo_def::limits::MO_LIMIT_COMMAND_TOTAL_ARG_BYTES {
            return Some("spawn_failed:command arguments exceed total byte limit");
        }
    }
    None
}

pub(crate) fn call_command(
    heap: &Heap,
    types: &TypeTable,
    #[cfg(unix)] resolver: &mut ResolverState,
    counters: CommandCounters<'_>,
    op: HostOpId,
    result_ty: u32,
    args: &[Value],
) -> Result<Value, HostError> {
    let open_folders = counters.open_folders;
    let open_processes = counters.open_processes;
    match op {
        HostOpId::CommandWithEnv
        | HostOpId::CommandAllowWorkspacePaths
        | HostOpId::CommandAllowReadPath => {
            let cap = crate::downcast_cap::<CommandCap>(&args[0], "Command capability");
            let env = if op == HostOpId::CommandWithEnv {
                let Some(env) = collect_command_env(&args[1]) else {
                    return command_error_tag(
                        heap,
                        types,
                        result_ty,
                        "spawn_failed:environment is not permitted",
                        "",
                    );
                };
                Some(env)
            } else {
                None
            };
            let next = match cap {
                CommandCap::Fake(fake) => CommandCap::Fake(fake.clone()),
                #[cfg(unix)]
                CommandCap::Real(root) => {
                    let mut profile = (*root.profile).clone();
                    if let Some(env) = env {
                        profile.env = env;
                    } else {
                        let paths = if op == HostOpId::CommandAllowWorkspacePaths {
                            if root.at_protected_root && !root.pending {
                                return command_error_tag(
                                    heap,
                                    types,
                                    result_ty,
                                    "outside_folder:",
                                    "narrow Command with within(...) before granting workspace paths under --data",
                                );
                            }
                            let inside = if root.pending {
                                let rel = root.prefix.as_deref().unwrap_or_default();
                                if root.protect_service_stores
                                    && is_reserved_service_store_path(rel)
                                {
                                    None
                                } else {
                                    resolve_checked(
                                        resolver,
                                        root.fd.as_fd(),
                                        rel,
                                        PathMode::Folder,
                                        root.protect_service_stores,
                                    )
                                    .ok()
                                    .filter(|resolved| {
                                        !root.at_protected_root
                                            || fstat(root.fd.as_fd()).ok().is_none_or(|root_st| {
                                                stat_identity(&root_st)
                                                    != stat_identity(&resolved.stat)
                                            })
                                    })
                                    .map(|resolved| resolved.fd)
                                }
                            } else {
                                fcntl_dupfd_cloexec(&root.fd, 0).ok()
                            };
                            let Some(inside) = inside.filter(|_| !root.forbidden) else {
                                return command_error_tag(
                                    heap,
                                    types,
                                    result_ty,
                                    "outside_folder:",
                                    "",
                                );
                            };
                            let requested = args[1].as_list();
                            if (requested.len() + profile.paths.len()) as u64
                                > mo_def::limits::MO_LIMIT_COMMAND_EXTRA_PATHS
                            {
                                return command_error_tag(
                                    heap,
                                    types,
                                    result_ty,
                                    "spawn_failed:too many extra paths",
                                    "",
                                );
                            }
                            requested
                                .iter()
                                .map(|value| {
                                    extra_command_path(
                                        resolver,
                                        inside.as_fd(),
                                        value.as_text(),
                                        true,
                                        root.protect_service_stores && !root.pending,
                                    )
                                })
                                .collect::<Option<Vec<_>>>()
                        } else {
                            let read = crate::downcast_cap::<crate::FolderCap>(
                                &args[1],
                                "ReadFiles capability",
                            );
                            let crate::FolderCap::Real(read) = read else {
                                return command_error_tag(
                                    heap,
                                    types,
                                    result_ty,
                                    "outside_folder:",
                                    args[2].as_text(),
                                );
                            };
                            let folder =
                                crate::real_files::resolve_folder_root(resolver, read).ok();
                            let protect_read = crate::real_files::protects_service_stores(read);
                            folder
                                .and_then(|fd| {
                                    extra_command_path(
                                        resolver,
                                        fd.as_fd(),
                                        args[2].as_text(),
                                        false,
                                        protect_read,
                                    )
                                })
                                .map(|path| vec![path])
                        };
                        let Some(paths) = paths else {
                            return command_error_tag(
                                heap,
                                types,
                                result_ty,
                                "outside_folder:",
                                "",
                            );
                        };
                        if (paths.len() + profile.paths.len()) as u64
                            > mo_def::limits::MO_LIMIT_COMMAND_EXTRA_PATHS
                        {
                            return command_error_tag(
                                heap,
                                types,
                                result_ty,
                                "spawn_failed:too many extra paths",
                                "",
                            );
                        }
                        profile.paths.extend(paths);
                    }
                    set_command_profile(root, profile)?
                }
            };
            #[cfg(not(unix))]
            let _ = env;
            let ok = find_case_tag(types, result_ty, "Ok");
            let ty = types.get(result_ty).cases[ok as usize].fields[0].ty;
            let value = heap.alloc_capability(Capability::Command, ty, Rc::new(next))?;
            Ok(heap.make_case(types, result_ty, ok, vec![value])?)
        }
        HostOpId::CommandAllowLoopback => {
            command_allow_loopback(heap, open_folders, result_ty, args)
        }
        HostOpId::CommandAllowPrograms => {
            command_allow_programs(heap, open_folders, result_ty, args)
        }
        HostOpId::CommandWithin => {
            let cap = crate::downcast_cap::<CommandCap>(&args[0], "Command capability");
            let raw = args[1].as_text();
            match cap {
                CommandCap::Fake(f) => command_within_fake(heap, f, result_ty, raw),
                #[cfg(unix)]
                CommandCap::Real(r) => {
                    command_within_real(heap, resolver, open_folders, r, result_ty, raw)
                }
            }
        }
        HostOpId::CommandRunExec => {
            let stdin_val = option_bytes(&args[3]);
            let stdin = stdin_val.as_ref().map(Value::as_bytes);
            let timeout = &args[4];
            let timeout_us = timeout.as_duration();
            if !(1000..=MO_LIMIT_COMMAND_DURATION_US).contains(&timeout_us) {
                return Err(HostError::Bug {
                    reason: "timeout below 1ms or above 1 hour",
                    detail: None,
                });
            }
            if args[2].as_list().len() as u64 > MO_LIMIT_COMMAND_ARGS {
                return Err(HostError::Bug {
                    reason: "too many command arguments",
                    detail: None,
                });
            }
            if let Some(error) = command_arguments_error(&args[2]) {
                return command_error_tag(heap, types, result_ty, error, "");
            }
            let cap = crate::downcast_cap::<CommandCap>(&args[0], "Command capability");
            match cap {
                CommandCap::Fake(f) => command_run_fake(heap, types, f, result_ty, args, stdin),
                #[cfg(unix)]
                CommandCap::Real(r) => command_run_real(
                    heap,
                    types,
                    resolver,
                    r,
                    result_ty,
                    args,
                    (timeout_us, counters.cancel),
                ),
            }
        }
        HostOpId::CommandSpawnExec => {
            let stdin_val = option_bytes(&args[3]);
            let stdin = stdin_val.as_ref().map(Value::as_bytes);
            if u64::from(open_processes.get()) >= MO_LIMIT_OPEN_PROCESSES {
                return Err(HostError::Bug {
                    reason: "too many processes open at once",
                    detail: None,
                });
            }
            if args[2].as_list().len() as u64 > MO_LIMIT_COMMAND_ARGS {
                return Err(HostError::Bug {
                    reason: "too many command arguments",
                    detail: None,
                });
            }
            if let Some(error) = command_arguments_error(&args[2]) {
                return command_error_tag(heap, types, result_ty, error, "");
            }
            let cap = crate::downcast_cap::<CommandCap>(&args[0], "Command capability");
            match cap {
                CommandCap::Fake(f) => {
                    command_spawn_fake(heap, types, f, open_processes, result_ty, args, stdin)
                }
                #[cfg(unix)]
                CommandCap::Real(r) => command_spawn_real(
                    heap,
                    types,
                    resolver,
                    (open_processes, counters.cancel),
                    r,
                    result_ty,
                    args,
                ),
            }
        }
        HostOpId::CommandProcessWriteStdin => {
            let proc = crate::downcast_cap::<ProcessCap>(&args[0], "Command.Process capability");
            let bytes = args[1].as_bytes();
            let timeout = args[2].as_duration();
            if !(1000..=MO_LIMIT_COMMAND_DURATION_US).contains(&timeout) {
                return Err(HostError::Bug {
                    reason: "timeout below 1ms or above 1 hour",
                    detail: None,
                });
            }
            let written = match proc {
                #[cfg(unix)]
                ProcessCap::Real(real) => {
                    let mut proc_opt = real.state.borrow_mut();
                    let Some(proc) = proc_opt.as_mut() else {
                        return Err(HostError::Internal {
                            reason: "command process state missing",
                        });
                    };
                    let Some(pipe) = proc.child.stdin.as_mut() else {
                        return command_error_tag(
                            heap,
                            types,
                            result_ty,
                            "spawn_failed:stdin is closed",
                            "",
                        );
                    };
                    let Some(deadline) = ExecDeadline::after(Duration::from_micros(timeout as u64))
                    else {
                        return command_error_tag(heap, types, result_ty, "timed_out", "");
                    };
                    match write_child_stdin(pipe, bytes, deadline, counters.cancel) {
                        Ok(count) => count,
                        Err(error) => {
                            return command_error_tag(
                                heap,
                                types,
                                result_ty,
                                "spawn_failed:stdin write failed: ",
                                &error.to_string(),
                            );
                        }
                    }
                }
                ProcessCap::Fake(fake) if fake.stdin_open.get() && fake.alive.get() => bytes.len(),
                ProcessCap::Fake(_) => {
                    return command_error_tag(
                        heap,
                        types,
                        result_ty,
                        "spawn_failed:stdin is closed",
                        "",
                    );
                }
            };
            Ok(heap.make_result(types, result_ty, Ok(Value::Int(written as i64)))?)
        }

        HostOpId::CommandProcessCloseStdin => {
            let proc = crate::downcast_cap::<ProcessCap>(&args[0], "Command.Process capability");
            match proc {
                #[cfg(unix)]
                ProcessCap::Real(real) => {
                    if let Some(st) = real.state.borrow_mut().as_mut() {
                        st.child.stdin.take();
                    }
                }
                ProcessCap::Fake(fake) => fake.stdin_open.set(false),
            }
            command_ok_unit(heap, types, result_ty)
        }

        HostOpId::CommandProcessPid => {
            let proc_cap =
                crate::downcast_cap::<ProcessCap>(&args[0], "Command.Process capability");
            match proc_cap {
                #[cfg(unix)]
                ProcessCap::Real(r) => {
                    Ok(Value::Int(r.state.borrow().as_ref().map_or(0, |st| st.pid)))
                }
                ProcessCap::Fake(f) => Ok(Value::Int(f.pid)),
            }
        }
        HostOpId::CommandProcessAlive => {
            let proc_cap =
                crate::downcast_cap::<ProcessCap>(&args[0], "Command.Process capability");
            match proc_cap {
                #[cfg(unix)]
                ProcessCap::Real(r) => {
                    let st_opt = r.state.borrow();
                    let Some(st) = st_opt.as_ref() else {
                        return Ok(Value::Bool(false));
                    };
                    if st.reaped || st.exit_status.is_some() || child_exited_nowait(&st.child) {
                        Ok(Value::Bool(false))
                    } else {
                        Ok(Value::Bool(true))
                    }
                }
                ProcessCap::Fake(f) => Ok(Value::Bool(f.alive.get())),
            }
        }
        HostOpId::CommandProcessKill => {
            let proc_cap =
                crate::downcast_cap::<ProcessCap>(&args[0], "Command.Process capability");
            match proc_cap {
                #[cfg(unix)]
                ProcessCap::Real(r) => {
                    if let Some(st) = r.state.borrow_mut().as_mut() {
                        reap_and_kill_tree(st);
                        let _ =
                            take_drainer_bounded(&mut st.out_reader, Duration::from_millis(250));
                        let _ =
                            take_drainer_bounded(&mut st.err_reader, Duration::from_millis(250));
                    }
                    command_ok_unit(heap, types, result_ty)
                }
                ProcessCap::Fake(f) => {
                    if f.alive.get() {
                        f.alive.set(false);
                        f.killed.set(true);
                    }
                    command_ok_unit(heap, types, result_ty)
                }
            }
        }
        HostOpId::CommandProcessWait => {
            let timeout_us = args[1].as_duration();
            if !(1000..=MO_LIMIT_COMMAND_DURATION_US).contains(&timeout_us) {
                return Err(HostError::Bug {
                    reason: "timeout below 1ms or above 1 hour",
                    detail: None,
                });
            }
            let proc_cap =
                crate::downcast_cap::<ProcessCap>(&args[0], "Command.Process capability");
            match proc_cap {
                #[cfg(unix)]
                ProcessCap::Real(r) => {
                    process_wait_real(heap, types, r, result_ty, timeout_us, counters.cancel)
                }
                ProcessCap::Fake(f) => {
                    f.alive.set(false);
                    if f.killed.get() {
                        f.out_cursor.set(f.stdout.len());
                        f.err_cursor.set(f.stderr.len());
                        command_ok_tuple(heap, types, result_ty, 137, Vec::new(), Vec::new())
                    } else {
                        let oc = f.out_cursor.get().min(f.stdout.len());
                        let ec = f.err_cursor.get().min(f.stderr.len());
                        let out_rem = f.stdout[oc..].to_vec();
                        let err_rem = f.stderr[ec..].to_vec();
                        f.out_cursor.set(f.stdout.len());
                        f.err_cursor.set(f.stderr.len());
                        command_ok_tuple(heap, types, result_ty, f.status, out_rem, err_rem)
                    }
                }
            }
        }
        HostOpId::CommandProcessPoll => {
            let max_bytes = args[1].as_int();
            if !(1..=(MO_LIMIT_COMMAND_OUTPUT_BYTES as i64)).contains(&max_bytes) {
                return Err(HostError::Bug {
                    reason: "max_bytes must be between 1 and 4194304",
                    detail: None,
                });
            }
            let max_len = max_bytes as usize;
            let proc_cap =
                crate::downcast_cap::<ProcessCap>(&args[0], "Command.Process capability");
            match proc_cap {
                #[cfg(unix)]
                ProcessCap::Real(r) => process_poll_real(heap, types, r, result_ty, max_len),
                ProcessCap::Fake(f) => {
                    if f.killed.get() {
                        f.alive.set(false);
                        f.out_cursor.set(f.stdout.len());
                        f.err_cursor.set(f.stderr.len());
                        return command_ok_poll_tuple(
                            heap,
                            types,
                            result_ty,
                            Vec::new(),
                            Vec::new(),
                            true,
                            137,
                        );
                    }
                    let oc = f.out_cursor.get().min(f.stdout.len());
                    let ec = f.err_cursor.get().min(f.stderr.len());
                    let o_end = oc.saturating_add(max_len).min(f.stdout.len());
                    let e_end = ec.saturating_add(max_len).min(f.stderr.len());
                    let out_slice = f.stdout[oc..o_end].to_vec();
                    let err_slice = f.stderr[ec..e_end].to_vec();
                    f.out_cursor.set(o_end);
                    f.err_cursor.set(e_end);
                    let done = o_end == f.stdout.len() && e_end == f.stderr.len();
                    if done {
                        f.alive.set(false);
                    }
                    let code = if done { f.status } else { -1 };
                    command_ok_poll_tuple(heap, types, result_ty, out_slice, err_slice, done, code)
                }
            }
        }
        _ => unreachable!("non-command hostop routed to command module"),
    }
}

#[cfg(unix)]
pub(crate) struct WorkerProcessLoan {
    state: Option<RealProcessState>,
}

#[cfg(unix)]
impl Drop for WorkerProcessLoan {
    fn drop(&mut self) {
        if let Some(st) = self.state.as_mut() {
            reap_and_kill_tree(st);
            let _ = take_drainer_bounded(&mut st.out_reader, Duration::from_millis(250));
            let _ = take_drainer_bounded(&mut st.err_reader, Duration::from_millis(250));
        }
    }
}

#[cfg(unix)]
pub(crate) struct SpawnedRealProcess {
    state: Option<RealProcessState>,
    open_processes: std::sync::Arc<crate::HandleCounter>,
}

#[cfg(unix)]
impl Drop for SpawnedRealProcess {
    fn drop(&mut self) {
        if let Some(st) = self.state.as_mut() {
            reap_and_kill_tree(st);
            let _ = take_drainer_bounded(&mut st.out_reader, Duration::from_millis(250));
            let _ = take_drainer_bounded(&mut st.err_reader, Duration::from_millis(250));
        }
        self.open_processes.release();
    }
}

#[cfg(unix)]
pub(crate) fn take_worker_process(
    value: &Value,
    op: HostOpId,
    args: &[Value],
) -> Option<(u32, WorkerProcessLoan)> {
    if matches!(
        op,
        HostOpId::CommandProcessWait | HostOpId::CommandProcessWriteStdin
    ) {
        let dur_idx = if op == HostOpId::CommandProcessWait {
            1
        } else {
            2
        };
        let timeout_us = args.get(dur_idx)?.as_duration();
        if !(1000..=MO_LIMIT_COMMAND_DURATION_US).contains(&timeout_us) {
            return None;
        }
    }
    let cap_obj = value.as_capability();
    let ProcessCap::Real(real) = cap_obj.inner.downcast_ref::<ProcessCap>()? else {
        return None;
    };
    if op == HostOpId::CommandProcessWait
        && real
            .state
            .borrow()
            .as_ref()
            .is_some_and(|st| st.captured.is_some())
    {
        return None;
    }
    let taken = real.state.borrow_mut().take()?;
    Some((cap_obj.type_idx, WorkerProcessLoan { state: Some(taken) }))
}

#[cfg(unix)]
pub(crate) fn restore_worker_process_on_worker(
    heap: &Heap,
    ty: u32,
    loan: &mut WorkerProcessLoan,
) -> Result<Value, HostError> {
    let Some(state) = loan.state.take() else {
        return Err(HostError::Internal {
            reason: "worker command process state missing",
        });
    };
    let cap = ProcessCap::Real(RealProcessCap {
        state: RefCell::new(Some(state)),
        open_processes: std::sync::Arc::new(crate::HandleCounter::new(1)),
    });
    Ok(heap.alloc_capability(Capability::Process, ty, Rc::new(cap))?)
}

#[cfg(unix)]
pub(crate) fn reclaim_worker_process(val: &Value) -> Option<WorkerProcessLoan> {
    let ProcessCap::Real(real) = val.as_capability().inner.downcast_ref::<ProcessCap>()? else {
        return None;
    };
    let taken = real.state.borrow_mut().take()?;
    Some(WorkerProcessLoan { state: Some(taken) })
}

#[cfg(unix)]
pub(crate) fn return_worker_process(target: &Value, mut loan: WorkerProcessLoan) {
    let Some(state) = loan.state.take() else {
        return;
    };
    if let Some(ProcessCap::Real(real)) = target.as_capability().inner.downcast_ref::<ProcessCap>()
    {
        *real.state.borrow_mut() = Some(state);
    }
}

#[cfg(unix)]
pub(crate) fn extract_spawned_process(
    types: &TypeTable,
    result_ty: u32,
    val: &Value,
) -> Option<SpawnedRealProcess> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let Value::ChoiceRef { tag, payload } = val else {
        return None;
    };
    if *tag != ok_tag {
        return None;
    }
    let cap_val = Value::Ref(payload.clone());
    let ProcessCap::Real(real) = cap_val.as_capability().inner.downcast_ref::<ProcessCap>()? else {
        return None;
    };
    let taken = real.state.borrow_mut().take()?;
    let open_processes = std::sync::Arc::clone(&real.open_processes);
    open_processes
        .reserve(
            MO_LIMIT_OPEN_PROCESSES + 1,
            "too many processes open at once",
        )
        .ok()?;
    Some(SpawnedRealProcess {
        state: Some(taken),
        open_processes,
    })
}

#[cfg(unix)]
pub(crate) fn wrap_spawned_process(
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
    mut spawned: SpawnedRealProcess,
) -> Result<Value, HostError> {
    let ok_tag = find_case_tag(types, result_ty, "Ok");
    let proc_ty = types.get(result_ty).cases[ok_tag as usize].fields[0].ty;
    let Some(state) = spawned.state.take() else {
        return Err(HostError::Internal {
            reason: "spawned command process state missing",
        });
    };
    let counter = std::sync::Arc::clone(&spawned.open_processes);
    std::mem::forget(spawned);
    let proc_cap = ProcessCap::Real(RealProcessCap {
        state: RefCell::new(Some(state)),
        open_processes: counter,
    });
    let proc_val = heap.alloc_capability(Capability::Process, proc_ty, Rc::new(proc_cap))?;
    Ok(heap.make_case(types, result_ty, ok_tag, vec![proc_val])?)
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;

    #[test]
    fn command_run_times_out_if_launcher_never_connects_to_status_socket() {
        let tmp = make_temp_dir().unwrap();
        let path = tmp.0.join(".mo-exec-status");
        let status = UnixListener::bind(&path).unwrap();
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "printf x; sleep 5; printf y; exec /bin/true </dev/null",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut ready = [0];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert_eq!(ready, *b"x");
        let mut stdout = child.stdout.take().unwrap();

        let deadline = ExecDeadline::after(Duration::from_millis(50)).unwrap();
        assert_eq!(
            confirm_command_exec(child, Some((status, path)), Some(deadline), None).unwrap_err(),
            ("timed_out", String::new())
        );
        assert_eq!(
            stdout.read(&mut ready).unwrap(),
            0,
            "launcher ran past the deadline"
        );
    }

    #[test]
    fn poll_drainer_streams_incremental_chunks_and_reports_eof() {
        let heap = Heap::new(1 << 20);
        let child = Command::new("/bin/sh")
            .args(["-c", "printf 'abc'; sleep 0.05; printf 'def'"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out_child = child;
        let out_pipe = out_child.stdout.take().unwrap();
        let drainer = Some(spawn_pipe_drainer(out_pipe, heap.budget().clone()).unwrap());
        let mut collected = Vec::new();
        let mut done = false;
        let start = Instant::now();
        while !done && start.elapsed() < Duration::from_secs(2) {
            let (chunk, eof) = poll_drainer_chunk(&drainer, 2).unwrap();
            collected.extend_from_slice(&chunk);
            done = eof;
            if !done && chunk.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(done);
        assert_eq!(collected, b"abcdef");
        let status = out_child.wait().unwrap();
        assert!(status.success());
    }
}
