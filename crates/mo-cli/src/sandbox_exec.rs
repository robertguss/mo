use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command as OsCommand, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mo_base::{DiagBag, Diagnostic, SourceMap};
use mo_bytecode::{
    BytecodeFile, Capability, FunctionKind, TypeKind, VerifiedBytecode, load as load_bytecode,
};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_BYTECODE_SIZE, MO_LIMIT_CHECK_CPU_SECONDS, MO_LIMIT_CHECK_MEMORY,
    MO_LIMIT_COMMAND_OUTPUT_BYTES, MO_LIMIT_DEFECT_TEXT_SIZE, MO_SOURCE_STACK_SIZE,
};
use mo_host::HostContext;
use mo_lower::lower_services;
use mo_vm::{Defect, Image, Outcome, Process, render_defect_raw};

use crate::cli::Cli;
use crate::fs_util::bytes_to_path;
use crate::identity::default_library_root;
use crate::index::push_json_str;
use crate::render::write_diagnostics;
use crate::run::find_core_entry;

static SANDBOX_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempSandboxDir {
    path: PathBuf,
}

impl TempSandboxDir {
    fn create() -> io::Result<Self> {
        let base = std::env::temp_dir();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = SANDBOX_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("mo-sandbox-{pid}-{seq}"));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate unique sandbox temp directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempSandboxDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn validate_root_dir(raw: &[u8]) -> Result<PathBuf, &'static str> {
    if raw.is_empty() || raw.contains(&0) {
        return Err("invalid --root directory");
    }
    let path = bytes_to_path(raw).into_owned();
    let Ok(meta) = std::fs::metadata(&path) else {
        return Err("invalid --root directory");
    };
    if !meta.is_dir() {
        return Err("invalid --root directory");
    }
    Ok(path)
}

struct SharedBufferWriter {
    buf: Rc<RefCell<Vec<u8>>>,
}

impl Write for SharedBufferWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut guard = self.buf.borrow_mut();
        if guard.len().saturating_add(data.len()) > MO_LIMIT_COMMAND_OUTPUT_BYTES as usize {
            return Err(io::Error::other("sandbox output exceeded limit"));
        }
        guard.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn parse_allowed_hosts_flag(raw: &[u8]) -> Result<Vec<String>, String> {
    let text =
        std::str::from_utf8(raw).map_err(|_| "--allow-hosts must be valid UTF-8".to_string())?;
    if text.trim().is_empty() {
        return Err("--allow-hosts requires at least one host".to_string());
    }
    let mut hosts = Vec::new();
    for part in text.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return Err("--allow-hosts contains an empty host entry".to_string());
        }
        hosts.push(trimmed.to_string());
    }
    Ok(hosts)
}

fn find_bytecode_entry(file: &BytecodeFile) -> Option<u32> {
    let mod0 = file.modules.first()?;
    let want = format!("{}.main.entry", file.string(mod0.name));
    file.functions.iter().enumerate().find_map(|(i, f)| {
        (f.module == 0 && f.kind == FunctionKind::Function && file.string(f.name) == want)
            .then_some(i as u32)
    })
}

fn read_bytecode_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("could not open compiled bytecode: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("could not stat compiled bytecode: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("compiled bytecode is not a regular file".to_string());
    }
    if meta.len() > MO_LIMIT_BYTECODE_SIZE {
        return Err("compiled bytecode exceeds MO_LIMIT_BYTECODE_SIZE".to_string());
    }
    let mut wire = Vec::with_capacity(meta.len() as usize);
    file.take(MO_LIMIT_BYTECODE_SIZE + 1)
        .read_to_end(&mut wire)
        .map_err(|e| format!("could not read compiled bytecode: {e}"))?;
    if (wire.len() as u64) > MO_LIMIT_BYTECODE_SIZE {
        return Err("compiled bytecode exceeds MO_LIMIT_BYTECODE_SIZE".to_string());
    }
    Ok(wire)
}

fn check_sandbox_manifest(
    file: &BytecodeFile,
    main_fn: u32,
    read_only: bool,
    has_allowed_hosts: bool,
) -> Result<bool, String> {
    let Some(func) = file.functions.get(main_fn as usize) else {
        return Err("the entry module has no main function".to_string());
    };
    if func.kind != FunctionKind::Function || file.types.get(func.result_type).kind != TypeKind::Int
    {
        return Err("entry function does not satisfy main's capability contract".to_string());
    }
    let mut uses_network = false;
    for param in &func.parameters {
        let ty = file.types.get(param.ty);
        if ty.kind != TypeKind::Capability {
            return Err("entry function accepts a non-capability parameter".to_string());
        }
        let Some(cap) = ty.capability else {
            return Err("invalid capability parameter".to_string());
        };
        match cap {
            Capability::Command => {
                return Err("Command capability is forbidden in mo run --sandbox".to_string());
            }
            Capability::Env => {
                return Err("Env capability is forbidden in mo run --sandbox".to_string());
            }
            Capability::HttpServer => {
                return Err("HttpServer capability is forbidden in mo run --sandbox".to_string());
            }
            Capability::Files if read_only => {
                return Err(
                    "Files capability is forbidden in --read-only mode; use ReadFiles".to_string(),
                );
            }
            Capability::Sqlite if read_only => {
                return Err("Sqlite capability is forbidden in --read-only mode".to_string());
            }
            Capability::Network => {
                if !has_allowed_hosts {
                    return Err("Network capability requires --allow-hosts".to_string());
                }
                uses_network = true;
            }
            _ => {}
        }
    }
    Ok(uses_network)
}

struct SandboxReport<'a> {
    ok: bool,
    exit_code: i32,
    timed_out: bool,
    refused_reason: Option<&'a str>,
    stdout_bytes: &'a [u8],
    stderr_bytes: &'a [u8],
    defect: Option<&'a str>,
}

fn emit_sandbox_json(output: &mut dyn Write, r: &SandboxReport<'_>) {
    let mut out = String::with_capacity(256 + r.stdout_bytes.len() + r.stderr_bytes.len());
    out.push_str("{\"ok\":");
    out.push_str(if r.ok { "true" } else { "false" });
    out.push_str(",\"exit_code\":");
    out.push_str(&r.exit_code.to_string());
    out.push_str(",\"timed_out\":");
    out.push_str(if r.timed_out { "true" } else { "false" });
    out.push_str(",\"refused_reason\":");
    match r.refused_reason {
        Some(reason) => push_json_str(&mut out, reason),
        None => out.push_str("null"),
    }
    out.push_str(",\"stdout\":");
    push_json_str(&mut out, &String::from_utf8_lossy(r.stdout_bytes));
    out.push_str(",\"stderr\":");
    push_json_str(&mut out, &String::from_utf8_lossy(r.stderr_bytes));
    out.push_str(",\"defect\":");
    match r.defect {
        Some(d) => push_json_str(&mut out, d),
        None => out.push_str("null"),
    }
    out.push_str("}\n");
    let _ = output.write_all(out.as_bytes());
    let _ = output.flush();
}

fn fail_sandbox(
    cli: &Cli,
    output: &mut dyn Write,
    errors: &mut dyn Write,
    exit_code: i32,
    reason: &str,
) -> i32 {
    if cli.json {
        emit_sandbox_json(
            output,
            &SandboxReport {
                ok: false,
                exit_code,
                timed_out: false,
                refused_reason: Some(reason),
                stdout_bytes: b"",
                stderr_bytes: b"",
                defect: None,
            },
        );
    } else {
        let _ = writeln!(errors, "mo run --sandbox: {reason}");
        let _ = errors.flush();
    }
    exit_code
}

fn render_defect_bounded(file: Option<&BytecodeFile>, defect: &Defect) -> String {
    let raw = match file {
        Some(f) => render_defect_raw(f, defect),
        None => format!("{}\n", defect.reason),
    };
    if raw.len() <= MO_LIMIT_DEFECT_TEXT_SIZE as usize {
        return raw;
    }
    let mut end = MO_LIMIT_DEFECT_TEXT_SIZE as usize;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    raw[..end].to_string()
}

fn current_exe_canonical() -> PathBuf {
    std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .unwrap_or_else(|| PathBuf::from("/proc/self/exe"))
}

fn apply_sandbox_rlimits(cli: &Cli) -> Result<(), &'static str> {
    if !cli.rlimit_child {
        return Ok(());
    }
    let apply_limits = if cli.unconfined && !cli.confine_child {
        mo_host::confine::apply_unconfined_sandbox_rlimits
    } else {
        mo_host::confine::apply_child_rlimits
    };
    apply_limits(MO_LIMIT_CHECK_MEMORY, MO_LIMIT_CHECK_CPU_SECONDS)
}

fn source_read_roots(entry: &Path) -> Vec<PathBuf> {
    let abs_entry = if entry.is_absolute() {
        entry.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(entry))
            .unwrap_or_else(|_| entry.to_path_buf())
    };
    let entry_dir = abs_entry
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut project_root = entry_dir.clone();
    if project_root.is_dir() {
        let mut cursor = project_root.as_path();
        for _ in 0..16 {
            if cursor.join("mo.toml").is_file() {
                project_root = cursor.to_path_buf();
                break;
            }
            let Some(parent) = cursor.parent() else {
                break;
            };
            cursor = parent;
        }
    }
    let mut roots = Vec::new();
    let canonical_root = std::fs::canonicalize(&project_root).unwrap_or(project_root);
    if canonical_root.exists() {
        roots.push(canonical_root);
    }
    if abs_entry.exists() {
        let canonical_entry = std::fs::canonicalize(&abs_entry).unwrap_or(abs_entry);
        if !roots.iter().any(|r| canonical_entry.starts_with(r)) {
            roots.push(canonical_entry);
        }
    }
    roots
}

fn read_pipe_bounded<R: Read>(mut pipe: R, max_bytes: usize, overflow: Arc<AtomicBool>) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > max_bytes {
                    let take = max_bytes.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                    overflow.store(true, Ordering::Release);
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf
}

struct ChildRun {
    status: Option<ExitStatus>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    output_overflow: bool,
}

fn spawn_and_wait_child(cmd: &mut OsCommand, deadline: Instant) -> Result<ChildRun, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not spawn sandbox child: {e}"))?;

    let cap = MO_LIMIT_COMMAND_OUTPUT_BYTES as usize;
    let overflow = Arc::new(AtomicBool::new(false));
    let out_overflow = Arc::clone(&overflow);
    let err_overflow = Arc::clone(&overflow);

    let out_reader = child
        .stdout
        .take()
        .map(|p| std::thread::spawn(move || read_pipe_bounded(p, cap, out_overflow)));
    let err_reader = child
        .stderr
        .take()
        .map(|p| std::thread::spawn(move || read_pipe_bounded(p, cap, err_overflow)));

    let mut timed_out = false;
    let mut output_overflow = false;
    let status = loop {
        if overflow.load(Ordering::Acquire) {
            output_overflow = true;
            mo_host::confine::kill_child_tree(child.id());
            let _ = child.kill();
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    mo_host::confine::kill_child_tree(child.id());
                    let _ = child.kill();
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break None,
        }
    };

    let stdout = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    if overflow.load(Ordering::Acquire) {
        output_overflow = true;
    }

    Ok(ChildRun {
        status,
        stdout,
        stderr,
        timed_out,
        output_overflow,
    })
}

fn report_timeout(
    cli: &Cli,
    timeout_secs: u64,
    out_bytes: &[u8],
    err_bytes: &[u8],
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    if cli.json {
        emit_sandbox_json(
            output,
            &SandboxReport {
                ok: false,
                exit_code: 124,
                timed_out: true,
                refused_reason: Some("sandbox execution timed out"),
                stdout_bytes: out_bytes,
                stderr_bytes: err_bytes,
                defect: None,
            },
        );
    } else {
        let _ = output.write_all(out_bytes);
        let _ = errors.write_all(err_bytes);
        let _ = writeln!(errors, "mo run --sandbox: timed out after {timeout_secs}s");
        let _ = errors.flush();
    }
    124
}

fn report_output_overflow(
    cli: &Cli,
    out_bytes: &[u8],
    err_bytes: &[u8],
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    if cli.json {
        emit_sandbox_json(
            output,
            &SandboxReport {
                ok: false,
                exit_code: 70,
                timed_out: false,
                refused_reason: None,
                stdout_bytes: out_bytes,
                stderr_bytes: err_bytes,
                defect: Some("sandbox output exceeded limit\n"),
            },
        );
    } else {
        let _ = output.write_all(out_bytes);
        let _ = output.flush();
        let _ = errors.write_all(err_bytes);
        let _ = writeln!(errors, "mo run --sandbox: sandbox output exceeded limit");
        let _ = errors.flush();
    }
    70
}

fn build_compile_child_command(cli: &Cli, exe: &Path, bc_path: &Path) -> OsCommand {
    let mut cmd = OsCommand::new(exe);
    cmd.arg("run").arg("--sandbox").arg("--rlimit-child");
    if cli.unconfined {
        cmd.arg("--unconfined");
    } else {
        cmd.arg("--confine-child");
    }
    cmd.arg("--sandbox-compile-out").arg(bc_path);
    if let Some(ref lib) = cli.library {
        cmd.arg("--lib");
        cmd.arg(bytes_to_path(lib).as_os_str());
    }
    cmd.arg("--").arg(bytes_to_path(cli.file(0)).as_os_str());
    cmd
}

fn build_exec_child_command(
    cli: &Cli,
    exe: &Path,
    bc_path: &Path,
    uses_network: bool,
) -> OsCommand {
    let mut cmd = OsCommand::new(exe);
    cmd.arg("run")
        .arg("--sandbox")
        .arg("--rlimit-child")
        .arg("--sandbox-exec-bc");
    cmd.arg("--engine").arg(cli.engine.to_string());
    if cli.unconfined {
        cmd.arg("--unconfined");
    } else {
        cmd.arg("--confine-child");
    }
    if cli.read_only {
        cmd.arg("--read-only");
    }
    if uses_network && let Some(ref hosts) = cli.allow_hosts {
        cmd.arg("--allow-hosts");
        cmd.arg(bytes_to_path(hosts).as_os_str());
    }
    if let Some(ref root) = cli.root {
        cmd.arg("--root");
        cmd.arg(bytes_to_path(root).as_os_str());
    }
    if let Some(sched) = cli.schedulers {
        cmd.arg("--schedulers").arg(sched.to_string());
    }
    cmd.arg("--max-heap")
        .arg(cli.limits.heap_size.to_string())
        .arg("--max-stack")
        .arg(cli.limits.stack_size.to_string())
        .arg("--max-depth")
        .arg(cli.limits.call_depth.to_string())
        .arg("--max-work")
        .arg(cli.max_work.to_string());
    cmd.arg("--").arg(bc_path);
    for arg in &cli.arguments {
        cmd.arg(bytes_to_path(arg).as_os_str());
    }
    cmd
}

fn run_confined_subprocess(
    cli: &Cli,
    exe: &Path,
    hosts: Option<Vec<String>>,
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
) -> i32 {
    let timeout_secs = if cli.timeout_seconds > 0 {
        u64::from(cli.timeout_seconds)
    } else {
        30
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);

    let scratch = match TempSandboxDir::create() {
        Ok(dir) => dir,
        Err(err) => {
            return fail_sandbox(
                cli,
                output,
                errors,
                125,
                &format!("could not create sandbox temp dir: {err}"),
            );
        }
    };
    let bc_path = scratch.path().join("program.bc");

    let mut compile_cmd = build_compile_child_command(cli, exe, &bc_path);
    let stage1 = match spawn_and_wait_child(&mut compile_cmd, deadline) {
        Ok(run) => run,
        Err(reason) => return fail_sandbox(cli, output, errors, 125, &reason),
    };
    if stage1.timed_out {
        return report_timeout(
            cli,
            timeout_secs,
            &stage1.stdout,
            &stage1.stderr,
            output,
            errors,
        );
    }
    if stage1.output_overflow {
        return report_output_overflow(cli, &stage1.stdout, &stage1.stderr, output, errors);
    }
    let stage1_code = stage1.status.and_then(|st| st.code()).unwrap_or(1);
    if stage1_code != 0 {
        if stage1_code == 125 {
            let raw = String::from_utf8_lossy(&stage1.stderr);
            let trimmed = raw.trim();
            let reason = trimmed
                .strip_prefix("mo run --sandbox: ")
                .unwrap_or(trimmed);
            return fail_sandbox(cli, output, errors, 125, reason);
        }
        if cli.json {
            emit_sandbox_json(
                output,
                &SandboxReport {
                    ok: false,
                    exit_code: stage1_code,
                    timed_out: false,
                    refused_reason: Some("program failed compilation check"),
                    stdout_bytes: b"",
                    stderr_bytes: &stage1.stderr,
                    defect: None,
                },
            );
        } else {
            let _ = errors.write_all(&stage1.stderr);
            let _ = errors.flush();
        }
        return stage1_code;
    }

    let wire = match read_bytecode_bounded(&bc_path) {
        Ok(bytes) => bytes,
        Err(reason) => return fail_sandbox(cli, output, errors, 1, &reason),
    };
    let bc_file = match load_bytecode(&wire) {
        Ok(file) => file,
        Err(err) => {
            return fail_sandbox(
                cli,
                output,
                errors,
                1,
                &format!("compiled bytecode verification failed: {}", err.reason),
            );
        }
    };
    let Some(main_fn) = find_bytecode_entry(&bc_file) else {
        return fail_sandbox(
            cli,
            output,
            errors,
            1,
            "the entry module has no main function",
        );
    };
    let uses_network =
        match check_sandbox_manifest(&bc_file, main_fn, cli.read_only, hosts.is_some()) {
            Ok(net) => net,
            Err(reason) => return fail_sandbox(cli, output, errors, 3, &reason),
        };
    if let Some(ref raw) = cli.root
        && let Err(msg) = validate_root_dir(raw)
    {
        return fail_sandbox(cli, output, errors, 2, msg);
    }
    if let Some(ref host_list) = hosts {
        let mut probe = HostContext::stdio(Vec::new(), Vec::new());
        if let Err(err) = probe.set_allowed_hosts(host_list) {
            return fail_sandbox(cli, output, errors, 2, &err);
        }
    }

    let mut exec_cmd = build_exec_child_command(cli, exe, &bc_path, uses_network);
    let stage2 = match spawn_and_wait_child(&mut exec_cmd, deadline) {
        Ok(run) => run,
        Err(reason) => return fail_sandbox(cli, output, errors, 125, &reason),
    };
    if stage2.timed_out {
        return report_timeout(
            cli,
            timeout_secs,
            &stage2.stdout,
            &stage2.stderr,
            output,
            errors,
        );
    }
    if stage2.output_overflow {
        return report_output_overflow(cli, &stage2.stdout, &stage2.stderr, output, errors);
    }

    let code = stage2.status.and_then(|st| st.code()).unwrap_or(1);
    if cli.json {
        let refused = if code == 3 || code == 125 {
            let raw = String::from_utf8_lossy(&stage2.stderr);
            let trimmed = raw.trim();
            Some(
                trimmed
                    .strip_prefix("mo run --sandbox: ")
                    .unwrap_or(trimmed)
                    .to_string(),
            )
        } else {
            None
        };
        let defect = if code == 70 {
            Some(String::from_utf8_lossy(&stage2.stderr).into_owned())
        } else {
            None
        };
        emit_sandbox_json(
            output,
            &SandboxReport {
                ok: code == 0,
                exit_code: code,
                timed_out: false,
                refused_reason: refused.as_deref(),
                stdout_bytes: &stage2.stdout,
                stderr_bytes: &stage2.stderr,
                defect: defect.as_deref(),
            },
        );
    } else {
        let _ = output.write_all(&stage2.stdout);
        let _ = output.flush();
        let _ = errors.write_all(&stage2.stderr);
        let _ = errors.flush();
    }
    code
}

type CompiledSource = (Vec<u8>, VerifiedBytecode, u32);
type CompileDiagErr = (i32, Vec<u8>);

fn compile_source_to_wire(cli: &Cli) -> Result<CompiledSource, CompileDiagErr> {
    let library = match &cli.library {
        Some(dir) => mo_check::LibraryMode::Directory(bytes_to_path(dir).into_owned()),
        None => mo_check::LibraryMode::Embedded {
            library: mo_check::default_embedded_library(),
            entry_root: default_library_root(),
        },
    };
    let load_opts = mo_check::LoadOptions {
        library,
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };

    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let entry = cli.file(0);

    let render_diag = |sources: &SourceMap, diags: &mut DiagBag| -> (i32, Vec<u8>) {
        let mut d_out = Vec::new();
        let mut d_err = Vec::new();
        let status = write_diagnostics(
            &mut d_out,
            &mut d_err,
            false,
            cli.command,
            sources,
            diags,
            None,
        );
        d_err.extend_from_slice(&d_out);
        (status, d_err)
    };

    type CompileErr = (i32, Vec<u8>);
    type LoweredOut = (Vec<u8>, mo_core::Program);

    std::thread::scope(|scope| {
        let builder = std::thread::Builder::new()
            .name("mo-sandbox-compile".to_string())
            .stack_size(MO_SOURCE_STACK_SIZE as usize);
        let handle = builder
            .spawn_scoped(scope, || -> Result<LoweredOut, CompileErr> {
                let Some(modules) = mo_check::load::load_program_with_manifest_observer(
                    &mut sources,
                    entry,
                    &load_opts,
                    &[],
                    &mut diags,
                    None,
                ) else {
                    return Err(render_diag(&sources, &mut diags));
                };
                if diags.has_any() {
                    return Err(render_diag(&sources, &mut diags));
                }
                let entry_span = modules.modules[0].syntax.span;
                let Some(program) = mo_check::check_program(Some(&sources), modules, &mut diags)
                else {
                    return Err(render_diag(&sources, &mut diags));
                };
                if diags.has_any() {
                    return Err(render_diag(&sources, &mut diags));
                }
                if program.entry.function.is_none() {
                    let _ = diags.push(Diagnostic::new(
                        ErrorCode::MainContract,
                        entry_span,
                        "the entry module has no main function",
                    ));
                    return Err(render_diag(&sources, &mut diags));
                }
                let Some(lowered) = lower_services(&program, Some(&sources), &mut diags) else {
                    return Err(render_diag(&sources, &mut diags));
                };
                let services_opt =
                    (!lowered.services.items.is_empty()).then_some(&lowered.services);
                if !check_program_services(
                    &lowered.arena,
                    &lowered.program,
                    services_opt,
                    &mut diags,
                ) {
                    return Err(render_diag(&sources, &mut diags));
                }
                let Some(wire) =
                    compile_services(&lowered.arena, &lowered.program, services_opt, &mut diags)
                else {
                    return Err(render_diag(&sources, &mut diags));
                };
                Ok((wire, lowered.program))
            })
            .map_err(|_| (1i32, b"sandbox compiler thread spawn failed".to_vec()))?;
        let (wire, core) = handle
            .join()
            .map_err(|_| (1i32, b"sandbox compiler thread panicked".to_vec()))??;
        let bc = load_bytecode(&wire).map_err(|_| (1i32, b"bytecode load failed".to_vec()))?;
        let main_fn =
            find_core_entry(&core, &bc).ok_or_else(|| (1i32, b"missing main entry".to_vec()))?;
        Ok((wire, bc, main_fn))
    })
}

fn run_sandbox_compile_child(
    cli: &Cli,
    out_raw: &[u8],
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
) -> i32 {
    mo_host::confine::enter_own_process_group();
    let out_path = bytes_to_path(out_raw).into_owned();
    let Some(work_dir) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return fail_sandbox(cli, output, errors, 125, "invalid --sandbox-compile-out");
    };
    if let Err(step) = apply_sandbox_rlimits(cli) {
        return fail_sandbox(
            cli,
            output,
            errors,
            125,
            &format!("rlimit setup failed: {step}"),
        );
    }
    if cli.confine_child {
        let exe = current_exe_canonical();
        let lib_dir = cli.library.as_deref().map(bytes_to_path);
        let entry_path = bytes_to_path(cli.file(0));
        let roots = source_read_roots(entry_path.as_ref());
        let read_refs: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
        if let Err(step) =
            mo_host::confine::confine_compile_child(&exe, work_dir, lib_dir.as_deref(), &read_refs)
        {
            return fail_sandbox(
                cli,
                output,
                errors,
                125,
                &format!("cannot confine child: {step}"),
            );
        }
    }
    let (wire, bc, main_fn) = match compile_source_to_wire(cli) {
        Ok(res) => res,
        Err((status, err_bytes)) => {
            let _ = errors.write_all(&err_bytes);
            let _ = errors.flush();
            return status;
        }
    };
    if find_bytecode_entry(&bc) != Some(main_fn) {
        let _ = writeln!(errors, "mo run --sandbox: missing main entry");
        let _ = errors.flush();
        return 1;
    }
    if let Err(err) = std::fs::write(&out_path, &wire) {
        return fail_sandbox(
            cli,
            output,
            errors,
            125,
            &format!("could not write compiled bytecode: {err}"),
        );
    }
    0
}

fn execute_bytecode_in_sandbox(
    cli: &Cli,
    bc_file: VerifiedBytecode,
    main_fn: u32,
    hosts: Option<Vec<String>>,
    root_dir: Option<PathBuf>,
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
) -> i32 {
    let (image, remaining_work) =
        match Image::init_bounded_remaining(bc_file, cli.limits, cli.max_work) {
            Ok(res) => res,
            Err(boxed) => {
                let (bc_err_file, defect) = *boxed;
                let text = render_defect_bounded(Some(&bc_err_file), &defect);
                if cli.json {
                    emit_sandbox_json(
                        output,
                        &SandboxReport {
                            ok: false,
                            exit_code: 70,
                            timed_out: false,
                            refused_reason: None,
                            stdout_bytes: b"",
                            stderr_bytes: b"",
                            defect: Some(&text),
                        },
                    );
                } else {
                    let _ = write!(errors, "bug: {text}");
                    let _ = errors.flush();
                }
                return 70;
            }
        };

    let mut args = Vec::with_capacity(cli.arguments.len());
    for raw in &cli.arguments {
        match std::str::from_utf8(raw) {
            Ok(s) => args.push(s.to_string()),
            Err(_) => return fail_sandbox(cli, output, errors, 2, "arguments are not valid UTF-8"),
        }
    }

    let captured_out = Rc::new(RefCell::new(Vec::new()));
    let captured_err = Rc::new(RefCell::new(Vec::new()));

    let mut host = if cli.json {
        HostContext::with_io(
            args,
            Vec::new(),
            io::empty(),
            SharedBufferWriter {
                buf: Rc::clone(&captured_out),
            },
            SharedBufferWriter {
                buf: Rc::clone(&captured_err),
            },
        )
    } else {
        HostContext::stdio(args, Vec::new())
    };
    host.set_read_only_sandbox(cli.read_only);
    if let Some(ref h) = hosts
        && let Err(e) = host.set_allowed_hosts(h)
    {
        return fail_sandbox(cli, output, errors, 2, &e);
    }
    #[cfg(unix)]
    if let Some(ref root) = root_dir
        && let Err(e) = host.set_root_dir(root)
    {
        return fail_sandbox(cli, output, errors, 2, &e);
    }

    let mut process = Process::new(&image, cli.limits, host);
    if let Err(error) = process.set_engine(cli.engine) {
        return fail_sandbox(cli, output, errors, 70, &error.to_string());
    }
    process.set_scheduler_workers(
        cli.schedulers
            .map_or_else(mo_vm::default_scheduler_workers, |n| n as usize),
    );
    let outcome = process.call_main_bounded(main_fn, remaining_work);
    let (ok, code, defect_opt) = match outcome {
        Outcome::Returned(val) => {
            let st = val.as_int() as i32;
            (st == 0, st, None)
        }
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            let text = render_defect_bounded(Some(image.file()), &d);
            (false, 70, Some(text))
        }
    };

    if cli.json {
        let ob = captured_out.borrow();
        let eb = captured_err.borrow();
        emit_sandbox_json(
            output,
            &SandboxReport {
                ok,
                exit_code: code,
                timed_out: false,
                refused_reason: None,
                stdout_bytes: &ob,
                stderr_bytes: &eb,
                defect: defect_opt.as_deref(),
            },
        );
    } else if let Some(ref def) = defect_opt {
        let _ = write!(errors, "bug: {def}");
        let _ = errors.flush();
    }
    code
}

fn run_sandbox_exec_child(
    cli: &Cli,
    hosts: Option<Vec<String>>,
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
) -> i32 {
    mo_host::confine::enter_own_process_group();
    let root_dir: Option<PathBuf> = match &cli.root {
        Some(raw) => match validate_root_dir(raw) {
            Ok(p) => Some(p),
            Err(msg) => return fail_sandbox(cli, output, errors, 2, msg),
        },
        None => None,
    };
    let bc_path = bytes_to_path(cli.file(0)).into_owned();
    let allow_network = hosts.is_some();

    if let Err(step) = apply_sandbox_rlimits(cli) {
        return fail_sandbox(
            cli,
            output,
            errors,
            125,
            &format!("rlimit setup failed: {step}"),
        );
    }
    if cli.confine_child {
        let exe = current_exe_canonical();
        let effective_root = root_dir.as_deref().or_else(|| Some(Path::new(".")));
        if let Err(step) = mo_host::confine::confine_sandbox_child(
            &exe,
            effective_root,
            cli.read_only,
            allow_network,
            None,
            &[bc_path.as_path()],
        ) {
            return fail_sandbox(
                cli,
                output,
                errors,
                125,
                &format!("cannot confine child: {step}"),
            );
        }
    }

    let wire = match read_bytecode_bounded(&bc_path) {
        Ok(bytes) => bytes,
        Err(reason) => return fail_sandbox(cli, output, errors, 125, &reason),
    };
    let bc_file = match load_bytecode(&wire) {
        Ok(file) => file,
        Err(err) => {
            return fail_sandbox(
                cli,
                output,
                errors,
                1,
                &format!("compiled bytecode verification failed: {}", err.reason),
            );
        }
    };
    let Some(main_fn) = find_bytecode_entry(&bc_file) else {
        return fail_sandbox(
            cli,
            output,
            errors,
            1,
            "the entry module has no main function",
        );
    };
    if let Err(reason) = check_sandbox_manifest(&bc_file, main_fn, cli.read_only, hosts.is_some()) {
        return fail_sandbox(cli, output, errors, 3, &reason);
    }

    execute_bytecode_in_sandbox(cli, bc_file, main_fn, hosts, root_dir, output, errors)
}

fn compile_and_run_sandboxed(
    cli: &Cli,
    hosts: Option<Vec<String>>,
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
) -> i32 {
    let (_, bc_file, main_fn) = match compile_source_to_wire(cli) {
        Ok(ok) => ok,
        Err((status, err_bytes)) => {
            if cli.json {
                emit_sandbox_json(
                    output,
                    &SandboxReport {
                        ok: false,
                        exit_code: status,
                        timed_out: false,
                        refused_reason: Some("program failed compilation check"),
                        stdout_bytes: b"",
                        stderr_bytes: &err_bytes,
                        defect: None,
                    },
                );
            } else {
                let _ = errors.write_all(&err_bytes);
                let _ = errors.flush();
            }
            return status;
        }
    };

    if let Err(reason) = check_sandbox_manifest(&bc_file, main_fn, cli.read_only, hosts.is_some()) {
        return fail_sandbox(cli, output, errors, 3, &reason);
    }

    let root_dir: Option<PathBuf> = match &cli.root {
        Some(raw) => match validate_root_dir(raw) {
            Ok(p) => Some(p),
            Err(msg) => return fail_sandbox(cli, output, errors, 2, msg),
        },
        None => None,
    };

    execute_bytecode_in_sandbox(cli, bc_file, main_fn, hosts, root_dir, output, errors)
}

#[must_use]
pub fn run_sandbox_run(
    cli: &Cli,
    output: &mut (dyn Write + Send),
    errors: &mut (dyn Write + Send),
) -> i32 {
    let hosts = match &cli.allow_hosts {
        Some(raw) => match parse_allowed_hosts_flag(raw) {
            Ok(h) => Some(h),
            Err(e) => return fail_sandbox(cli, output, errors, 2, &e),
        },
        None => None,
    };

    if let Some(ref out_raw) = cli.sandbox_compile_out {
        return run_sandbox_compile_child(cli, out_raw, output, errors);
    }
    if cli.sandbox_exec_bc {
        return run_sandbox_exec_child(cli, hosts, output, errors);
    }

    if !cli.confine_child
        && !cli.rlimit_child
        && let Some(exe) = mo_host::confine::trampoline_exe()
    {
        return run_confined_subprocess(cli, exe, hosts, output, errors);
    }

    compile_and_run_sandboxed(cli, hosts, output, errors)
}
