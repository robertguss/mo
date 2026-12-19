use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mo_base::{
    DiagBag, Diagnostic, DisplayMetrics, RenderFormat, SourceMap, Span, TerminalEncoding,
    render_diagnostic_default,
};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_LIMIT_CHECK_WALL_US, MO_LIMIT_SERVICE_METADATA, MO_LIMIT_SERVICES,
    MO_LIMIT_UPGRADE_COMPILE_CPU_SECONDS, MO_LIMIT_UPGRADE_COMPILE_MEMORY,
    MO_LIMIT_UPGRADE_COMPILE_WALL_US, MO_LIMIT_UPGRADE_REPORT_BYTES,
    MO_LIMIT_UPGRADE_RETAINED_BYTES,
};

const UNICODE_METRICS: DisplayMetrics = DisplayMetrics {
    next_grapheme: mo_prim::unicode16::next_grapheme_bytes,
    display_width: mo_prim::unicode16::display_width_bytes,
};

fn write_bundle_diags(sources: &SourceMap, diags: &mut DiagBag, errors: &mut dyn Write) {
    diags.sort();
    for d in diags.items() {
        if let Ok(buf) = render_diagnostic_default(
            sources,
            d,
            RenderFormat::Text,
            TerminalEncoding::Utf8,
            UNICODE_METRICS,
        ) {
            let _ = errors.write_all(&buf);
        } else {
            let _ = writeln!(errors, "error E{:04}: {}", d.code as u16, d.message);
        }
    }
    let _ = errors.flush();
}

use crate::binary::compile_context::read_compile_context;
use crate::binary::sha256_bytes;
use crate::store::programs::StoredProgram;

use super::bundle::compile_bundle_for;
use super::{UpgradeImage, UpgradeReport, load_service_image_with_hint};

#[must_use]
pub fn can_confine() -> bool {
    mo_host::confine::can_confine()
}

fn create_private_work_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    let mut rnd = [0u8; 8];
    for _ in 0..32 {
        getrandom::fill(&mut rnd).map_err(|e| format!("entropy for compile dir: {e}"))?;
        let name = format!("mo-upgrade-{:016x}", u64::from_le_bytes(rnd));
        let candidate = base.join(name);
        match fs::create_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))
                        .map_err(|e| format!("chmod compile dir: {e}"))?;
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create compile dir: {e}")),
        }
    }
    Err("create compile dir: exhausted unique directory names".to_string())
}

fn create_private_diag_file(path: &Path) -> Result<fs::File, String> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
        .map_err(|e| format!("create diag file {}: {e}", path.display()))
}

const ACTOR_CONTEXTS_MAGIC: &[u8; 5] = b"MOAC\x01";

fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let link_meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !link_meta.file_type().is_file() {
        return Err("compiler artifact is not a regular file".to_string());
    }
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("compiler artifact is not a regular file".to_string());
    }
    if meta.len() > max_bytes as u64 {
        return Err("compiler artifact exceeds size limit".to_string());
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > max_bytes {
        return Err("compiler artifact exceeds size limit".to_string());
    }
    Ok(buf)
}

fn read_bounded_diag(path: &Path, max_bytes: usize) -> String {
    let Ok(link_meta) = fs::symlink_metadata(path) else {
        return String::new();
    };
    if !link_meta.file_type().is_file() {
        return String::new();
    }
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(meta) = file.metadata() else {
        return String::new();
    };
    if !meta.is_file() {
        return String::new();
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    if file.take(max_bytes as u64).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn encode_actor_contexts(map: &HashMap<String, Vec<u8>>) -> Option<Vec<u8>> {
    if map.len() > MO_LIMIT_SERVICES as usize {
        return None;
    }
    let mut entries: Vec<(&String, &Vec<u8>)> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = Vec::with_capacity(9);
    out.extend_from_slice(ACTOR_CONTEXTS_MAGIC);
    out.extend_from_slice(&u32::try_from(entries.len()).ok()?.to_le_bytes());
    for (name, ctx) in entries {
        out.extend_from_slice(&u32::try_from(name.len()).ok()?.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&u32::try_from(ctx.len()).ok()?.to_le_bytes());
        out.extend_from_slice(ctx);
    }
    Some(out)
}

fn decode_actor_contexts(bytes: &[u8]) -> Option<HashMap<String, Vec<u8>>> {
    if bytes.len() < 9 || &bytes[..5] != ACTOR_CONTEXTS_MAGIC {
        return None;
    }
    let count = u32::from_le_bytes(bytes[5..9].try_into().ok()?) as usize;
    if count > MO_LIMIT_SERVICES as usize {
        return None;
    }
    let mut pos = 9usize;
    let mut out = HashMap::with_capacity(count);
    for _ in 0..count {
        let name_len = u32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
        pos += 4;
        let name_bytes = bytes.get(pos..pos.checked_add(name_len)?)?;
        pos += name_len;
        let name = std::str::from_utf8(name_bytes).ok()?.to_string();
        let ctx_len = u32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
        pos += 4;
        if ctx_len > MO_LIMIT_SERVICE_METADATA as usize {
            return None;
        }
        let ctx_bytes = bytes.get(pos..pos.checked_add(ctx_len)?)?;
        pos += ctx_len;
        let parsed = read_compile_context(ctx_bytes)?;
        let meta_bytes = parsed.metadata.as_deref()?;
        crate::binary::compile_context::read_compile_metadata(meta_bytes)?;
        if out.insert(name, ctx_bytes.to_vec()).is_some() {
            return None;
        }
    }
    if pos != bytes.len() {
        return None;
    }
    Some(out)
}

pub struct CompileJob {
    work_dir: PathBuf,
    executable: PathBuf,
    library: Option<PathBuf>,
    source_path: PathBuf,
    old_path: Option<PathBuf>,
    ctx_path: Option<PathBuf>,
    output_bc: PathBuf,
    output_ctx: PathBuf,
    output_actors: PathBuf,
    diag_file: PathBuf,
    check_diag_file: PathBuf,
    child: Child,
    deadline: Instant,
    run_checks: bool,
    confine: bool,
    checking: bool,
    bundle: Vec<u8>,
    build_digest: [u8; 32],
    ordinal: u64,
    actor: Option<String>,
}

pub enum CompilePoll {
    Running,
    Finished(Box<Result<UpgradeImage, (u16, &'static str, String)>>),
}

impl CompileJob {
    #[expect(
        clippy::too_many_arguments,
        reason = "spawning a compile child requires executable, library, bundle, old/migration/context inputs, check/confine flags, and identity"
    )]
    pub fn start(
        executable: &Path,
        library: Option<&Path>,
        bundle: Vec<u8>,
        old_bundle: Option<&[u8]>,
        migration: Option<&str>,
        context: Option<&[u8]>,
        run_checks: bool,
        confine: bool,
        build_digest: [u8; 32],
        ordinal: u64,
    ) -> Result<Self, String> {
        Self::start_for_actor(
            executable,
            library,
            bundle,
            old_bundle,
            migration,
            context,
            run_checks,
            confine,
            build_digest,
            ordinal,
            None,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "spawning a compile child requires executable, library, bundle, old/migration/context inputs, check/confine flags, identity, and actor selector"
    )]
    pub fn start_for_actor(
        executable: &Path,
        library: Option<&Path>,
        bundle: Vec<u8>,
        old_bundle: Option<&[u8]>,
        migration: Option<&str>,
        context: Option<&[u8]>,
        run_checks: bool,
        confine: bool,
        build_digest: [u8; 32],
        ordinal: u64,
        actor: Option<&str>,
    ) -> Result<Self, String> {
        let work_dir = create_private_work_dir()?;

        let source_path = work_dir.join("candidate.mosb");
        fs::write(&source_path, &bundle).map_err(|e| format!("write candidate bundle: {e}"))?;

        let output_bc = work_dir.join("candidate.bc");
        let output_ctx = work_dir.join("candidate.bc.context");
        let output_actors = work_dir.join("candidate.bc.actors");
        let diag_file = work_dir.join("diagnostics.txt");
        let check_diag_file = work_dir.join("check-diagnostics.txt");

        let mut cmd = Command::new(executable);
        cmd.arg("emit")
            .arg(&source_path)
            .arg("--bundle")
            .arg("-o")
            .arg(&output_bc)
            .arg("--rlimit-child");
        if confine {
            cmd.arg("--confine-child");
        }
        if let Some(lib) = library {
            cmd.arg("--lib").arg(lib);
        }
        if let Some(actor_name) = actor {
            cmd.arg("--actor").arg(actor_name);
        }
        let old_path = if let Some(old) = old_bundle {
            let p = work_dir.join("old.mosb");
            fs::write(&p, old).map_err(|e| format!("write old bundle: {e}"))?;
            cmd.arg("--old-bundle").arg(&p);
            Some(p)
        } else {
            None
        };
        if let Some(mig) = migration.filter(|m| !m.is_empty()) {
            cmd.arg("--migrate").arg(mig);
        }
        let ctx_path = if let Some(ctx) = context {
            let p = work_dir.join("context.mocc");
            fs::write(&p, ctx).map_err(|e| format!("write context: {e}"))?;
            cmd.arg("--context").arg(&p);
            Some(p)
        } else {
            None
        };
        let err_handle = create_private_diag_file(&diag_file)?;
        cmd.current_dir(&work_dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(err_handle));
        #[cfg(unix)]
        cmd.process_group(0);

        let child = cmd
            .spawn()
            .map_err(|e| format!("spawn compiler child: {e}"))?;
        let deadline = Instant::now() + Duration::from_micros(MO_LIMIT_UPGRADE_COMPILE_WALL_US);
        Ok(Self {
            work_dir,
            executable: executable.to_path_buf(),
            library: library.map(Path::to_path_buf),
            source_path,
            old_path,
            ctx_path,
            output_bc,
            output_ctx,
            output_actors,
            diag_file,
            check_diag_file,
            child,
            deadline,
            run_checks,
            confine,
            checking: false,
            bundle,
            build_digest,
            ordinal,
            actor: actor.map(str::to_string),
        })
    }

    pub fn set_deadline_for_test(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }

    #[must_use]
    pub fn diag_file_path(&self) -> &Path {
        &self.diag_file
    }

    fn start_check_stage(&mut self) -> Result<(), String> {
        let mut cmd = Command::new(&self.executable);
        cmd.arg("test")
            .arg(&self.source_path)
            .arg("--bundle")
            .args(["--jobs", "1"])
            .arg("--rlimit-child");
        if self.confine {
            cmd.arg("--confine-child");
        }
        if let Some(ref lib) = self.library {
            cmd.arg("--lib").arg(lib);
        }
        if let Some(ref actor_name) = self.actor {
            cmd.arg("--actor").arg(actor_name);
        }
        if let Some(ref old_p) = self.old_path {
            cmd.arg("--old-bundle").arg(old_p);
        }
        if let Some(ref ctx_p) = self.ctx_path {
            cmd.arg("--context").arg(ctx_p);
        }
        let err_handle = create_private_diag_file(&self.check_diag_file)?;
        cmd.current_dir(&self.work_dir)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(err_handle));
        #[cfg(unix)]
        cmd.process_group(0);
        self.child = cmd.spawn().map_err(|e| format!("spawn check child: {e}"))?;
        self.checking = true;
        self.deadline = Instant::now() + Duration::from_micros(MO_LIMIT_CHECK_WALL_US);
        Ok(())
    }

    pub fn poll(&mut self) -> CompilePoll {
        match self.child.try_wait() {
            Ok(None) => {
                if Instant::now() >= self.deadline {
                    mo_host::confine::kill_child_tree(self.child.id());
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return if self.checking {
                        CompilePoll::Finished(Box::new(Err((
                            ErrorCode::PlanUnfinished as u16,
                            "check",
                            "the checks did not finish inside their limits".to_string(),
                        ))))
                    } else {
                        CompilePoll::Finished(Box::new(Err((
                            ErrorCode::UpgradeCompileBudget as u16,
                            "budget",
                            "candidate compilation exceeded its time limit".to_string(),
                        ))))
                    };
                }
                CompilePoll::Running
            }
            Ok(Some(status)) => {
                if !status.success() {
                    #[cfg(unix)]
                    let sig_xcpu = status.signal() == Some(24);
                    #[cfg(not(unix))]
                    let sig_xcpu = false;
                    if sig_xcpu {
                        return if self.checking {
                            CompilePoll::Finished(Box::new(Err((
                                ErrorCode::PlanUnfinished as u16,
                                "check",
                                "the checks did not finish inside their limits".to_string(),
                            ))))
                        } else {
                            CompilePoll::Finished(Box::new(Err((
                                ErrorCode::UpgradeCompileBudget as u16,
                                "budget",
                                "candidate compilation exceeded its time limit".to_string(),
                            ))))
                        };
                    }
                    let diag_path = if self.checking {
                        &self.check_diag_file
                    } else {
                        &self.diag_file
                    };
                    let raw =
                        read_bounded_diag(diag_path, MO_LIMIT_UPGRADE_REPORT_BYTES as usize * 8);
                    let detail = raw.trim();
                    if self.checking {
                        let code = if detail.contains("E1433:") {
                            ErrorCode::ChecksFailed as u16
                        } else {
                            ErrorCode::PlanUnfinished as u16
                        };
                        let msg = detail
                            .strip_prefix("error E1433: ")
                            .or_else(|| detail.strip_prefix("error E1432: "))
                            .unwrap_or(if detail.is_empty() {
                                "the checks did not finish inside their limits"
                            } else {
                                detail
                            });
                        return CompilePoll::Finished(Box::new(Err((
                            code,
                            "check",
                            msg.to_string(),
                        ))));
                    }
                    let code = if detail.contains("E1422:") {
                        ErrorCode::UpgradeMigrationSignature as u16
                    } else {
                        ErrorCode::UpgradeCompileDiagnostic as u16
                    };
                    let msg = if detail.is_empty() {
                        "compiler child failed or exceeded its budget".to_string()
                    } else {
                        detail.to_string()
                    };
                    return CompilePoll::Finished(Box::new(Err((code, "compile", msg))));
                }

                if self.run_checks && !self.checking {
                    if let Err(msg) = self.start_check_stage() {
                        return CompilePoll::Finished(Box::new(Err((
                            ErrorCode::PlanUnfinished as u16,
                            "check",
                            msg,
                        ))));
                    }
                    return CompilePoll::Running;
                }

                let Ok(wire) =
                    read_bounded_file(&self.output_bc, MO_LIMIT_UPGRADE_RETAINED_BYTES as usize)
                else {
                    return CompilePoll::Finished(Box::new(Err((
                        ErrorCode::UpgradeCompileDiagnostic as u16,
                        "compile",
                        "compiled candidate bytecode could not be read".to_string(),
                    ))));
                };
                let Ok(ctx_bytes) =
                    read_bounded_file(&self.output_ctx, MO_LIMIT_SERVICE_METADATA as usize)
                else {
                    return CompilePoll::Finished(Box::new(Err((
                        ErrorCode::UpgradeCompileDiagnostic as u16,
                        "compile",
                        "compiled candidate context could not be read".to_string(),
                    ))));
                };
                let Ok(actors_bytes) = read_bounded_file(
                    &self.output_actors,
                    MO_LIMIT_UPGRADE_RETAINED_BYTES as usize,
                ) else {
                    return CompilePoll::Finished(Box::new(Err((
                        ErrorCode::UpgradeCompileDiagnostic as u16,
                        "compile",
                        "compiled candidate actor contexts could not be read".to_string(),
                    ))));
                };
                let Some(actor_contexts) = decode_actor_contexts(&actors_bytes) else {
                    return CompilePoll::Finished(Box::new(Err((
                        ErrorCode::UpgradeCompileDiagnostic as u16,
                        "compile",
                        "compiled candidate actor contexts failed validation".to_string(),
                    ))));
                };
                let Some(ctx) = read_compile_context(&ctx_bytes) else {
                    return CompilePoll::Finished(Box::new(Err((
                        ErrorCode::UpgradeCompileDiagnostic as u16,
                        "compile",
                        "compiler context failed validation".to_string(),
                    ))));
                };
                let Some(meta_bytes) = ctx.metadata.as_deref() else {
                    return CompilePoll::Finished(Box::new(Err((
                        ErrorCode::UpgradeCompileDiagnostic as u16,
                        "compile",
                        "compiled candidate metadata is missing".to_string(),
                    ))));
                };
                let Some(meta) = crate::binary::compile_context::read_compile_metadata(meta_bytes)
                else {
                    return CompilePoll::Finished(Box::new(Err((
                        ErrorCode::UpgradeCompileDiagnostic as u16,
                        "compile",
                        "compiled candidate metadata is invalid".to_string(),
                    ))));
                };
                let module_hint = self
                    .actor
                    .as_deref()
                    .and_then(|a| crate::store_path::resolve_durable_actor_module(&self.bundle, a));
                let (image, service) = match load_service_image_with_hint(
                    &wire,
                    mo_vm::Limits::default(),
                    self.actor.as_deref(),
                    module_hint.as_deref(),
                    Some(&meta.schema),
                ) {
                    Ok(v) => v,
                    Err(msg) => {
                        return CompilePoll::Finished(Box::new(Err((
                            ErrorCode::UpgradeCompileDiagnostic as u16,
                            "compile",
                            msg,
                        ))));
                    }
                };
                let image_key = image.file().program_checksum ^ (u64::from(service) << 32);
                let program = StoredProgram {
                    source: sha256_bytes(&self.bundle),
                    build: self.build_digest,
                    schema: sha256_bytes(&meta.schema),
                    context_digest: ctx.digest,
                    image: image_key,
                    ordinal: self.ordinal,
                    bundle: self.bundle.clone(),
                    context: ctx_bytes,
                };
                CompilePoll::Finished(Box::new(Ok(UpgradeImage {
                    image,
                    service,
                    program,
                    wire,
                    actor_contexts,
                    schema_synthesized: false,
                })))
            }
            Err(e) => CompilePoll::Finished(Box::new(Err((
                ErrorCode::UpgradeCompileDiagnostic as u16,
                "compile",
                format!("compiler child wait failed: {e}"),
            )))),
        }
    }

    pub fn cancel(&mut self) {
        mo_host::confine::kill_child_tree(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for CompileJob {
    fn drop(&mut self) {
        self.cancel();
        let _ = fs::remove_dir_all(&self.work_dir);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI emit --bundle entrypoint forwards all optional bundle compilation flags"
)]
pub fn execute_emit_bundle(
    bundle_path: &Path,
    output_path: &Path,
    old_bundle_path: Option<&Path>,
    migration: Option<&str>,
    context_path: Option<&Path>,
    context_out_path: Option<&Path>,
    library: Option<&Path>,
    build_digest: [u8; 32],
    rlimit_child: bool,
    confine_child: bool,
    errors: &mut dyn Write,
) -> i32 {
    execute_emit_bundle_for(
        bundle_path,
        output_path,
        old_bundle_path,
        migration,
        context_path,
        context_out_path,
        library,
        None,
        build_digest,
        rlimit_child,
        confine_child,
        errors,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI emit --bundle entrypoint forwards all optional bundle compilation flags"
)]
pub fn execute_emit_bundle_for(
    bundle_path: &Path,
    output_path: &Path,
    old_bundle_path: Option<&Path>,
    migration: Option<&str>,
    context_path: Option<&Path>,
    context_out_path: Option<&Path>,
    library: Option<&Path>,
    actor: Option<&str>,
    build_digest: [u8; 32],
    rlimit_child: bool,
    confine_child: bool,
    errors: &mut dyn Write,
) -> i32 {
    if rlimit_child || confine_child {
        mo_host::confine::enter_own_process_group();
    }
    let apply_limits = if confine_child {
        mo_host::confine::apply_child_rlimits
    } else {
        mo_host::confine::apply_unconfined_sandbox_rlimits
    };
    if rlimit_child
        && let Err(step) = apply_limits(
            MO_LIMIT_UPGRADE_COMPILE_MEMORY,
            MO_LIMIT_UPGRADE_COMPILE_CPU_SECONDS,
        )
    {
        let _ = writeln!(errors, "mo: cannot confine the child: {step}");
        let _ = errors.flush();
        return 125;
    }
    if confine_child {
        let exe = std::env::current_exe()
            .ok()
            .map(|p| fs::canonicalize(&p).unwrap_or(p))
            .unwrap_or_else(|| PathBuf::from("/proc/self/exe"));
        let work_dir = output_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut read_files: Vec<&Path> = vec![bundle_path];
        if let Some(p) = old_bundle_path {
            read_files.push(p);
        }
        if let Some(p) = context_path {
            read_files.push(p);
        }
        if let Err(step) =
            mo_host::confine::confine_compile_child(&exe, work_dir, library, &read_files)
        {
            let _ = writeln!(errors, "mo: cannot confine the child: {step}");
            let _ = errors.flush();
            return 125;
        }
    }
    let emit_bad_bundle = |err: &mut dyn Write| {
        let s = SourceMap::new();
        let mut d = DiagBag::new();
        let _ = d.push(Diagnostic::new(
            ErrorCode::UpgradeBundleFormat,
            Span::NONE,
            "source bundle is malformed or unreadable",
        ));
        write_bundle_diags(&s, &mut d, err);
    };
    let Ok(bundle_bytes) = fs::read(bundle_path) else {
        emit_bad_bundle(errors);
        return 1;
    };
    let old_bytes = match old_bundle_path {
        Some(p) => match fs::read(p) {
            Ok(b) => Some(b),
            Err(_) => {
                emit_bad_bundle(errors);
                return 1;
            }
        },
        None => None,
    };
    let ctx_bytes = match context_path {
        Some(p) => match fs::read(p) {
            Ok(b) => Some(b),
            Err(_) => {
                emit_bad_bundle(errors);
                return 1;
            }
        },
        None => None,
    };

    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let compiled = compile_bundle_for(
        &bundle_bytes,
        old_bytes.as_deref(),
        migration,
        ctx_bytes.as_deref(),
        library,
        build_digest,
        actor,
        &mut diags,
        &mut sources,
    );
    let Some(res) = compiled else {
        if let Some(first) = diags.items().first() {
            let msg = first.message.as_str_lossy();
            if first.code == ErrorCode::UpgradeRecordedCompile {
                let _ = write!(errors, "{msg}");
                if !msg.ends_with('\n') {
                    let _ = writeln!(errors);
                }
                let _ = errors.flush();
                return 70;
            }
            if first.code == ErrorCode::UpgradeTimerInterval {
                let _ = write!(errors, "{msg}");
                if !msg.ends_with('\n') {
                    let _ = writeln!(errors);
                }
                let _ = errors.flush();
                return 69;
            }
        }
        write_bundle_diags(&sources, &mut diags, errors);
        return 1;
    };

    if fs::write(output_path, &res.wire).is_err() {
        let _ = writeln!(errors, "mo: could not write compiled bytecode");
        return 1;
    }
    let default_ctx_out = {
        let mut s = output_path.as_os_str().to_os_string();
        s.push(".context");
        PathBuf::from(s)
    };
    let ctx_dest = context_out_path.unwrap_or(default_ctx_out.as_path());
    if fs::write(ctx_dest, &res.program.context).is_err() {
        let _ = writeln!(errors, "mo: could not write compile context");
        return 1;
    }
    let actors_out = {
        let mut s = output_path.as_os_str().to_os_string();
        s.push(".actors");
        PathBuf::from(s)
    };
    let Some(actors_bytes) = encode_actor_contexts(&res.actor_contexts) else {
        let _ = writeln!(errors, "mo: could not encode actor compile contexts");
        return 1;
    };
    if fs::write(&actors_out, &actors_bytes).is_err() {
        let _ = writeln!(errors, "mo: could not write actor compile contexts");
        return 1;
    }
    0
}

#[expect(
    clippy::too_many_arguments,
    reason = "synchronous bundle compile forwards all inputs and populates UpgradeReport"
)]
pub fn compile_image_sync(
    bundle_bytes: &[u8],
    old_bundle: Option<&[u8]>,
    migration: Option<&str>,
    context: Option<&[u8]>,
    library: Option<&Path>,
    build_digest: [u8; 32],
    ordinal: u64,
    report: &mut UpgradeReport,
) -> Option<UpgradeImage> {
    compile_image_sync_for(
        bundle_bytes,
        old_bundle,
        migration,
        context,
        library,
        None,
        build_digest,
        ordinal,
        report,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "synchronous bundle compile forwards all inputs and populates UpgradeReport"
)]
pub fn compile_image_sync_for(
    bundle_bytes: &[u8],
    old_bundle: Option<&[u8]>,
    migration: Option<&str>,
    context: Option<&[u8]>,
    library: Option<&Path>,
    actor: Option<&str>,
    build_digest: [u8; 32],
    ordinal: u64,
    report: &mut UpgradeReport,
) -> Option<UpgradeImage> {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let compiled = compile_bundle_for(
        bundle_bytes,
        old_bundle,
        migration,
        context,
        library,
        build_digest,
        actor,
        &mut diags,
        &mut sources,
    );
    let Some(mut res) = compiled else {
        let mut detail = String::new();
        let mut has_mig_sig = false;
        let mut has_init_fail = false;
        let mut has_timer_fail = false;
        for d in diags.items() {
            if d.code == ErrorCode::UpgradeMigrationSignature {
                has_mig_sig = true;
            } else if d.code == ErrorCode::UpgradeRecordedCompile {
                has_init_fail = true;
            } else if d.code == ErrorCode::UpgradeTimerInterval {
                has_timer_fail = true;
            }
            if matches!(
                d.code,
                ErrorCode::UpgradeRecordedCompile | ErrorCode::UpgradeTimerInterval
            ) {
                let msg = d.message.as_str_lossy();
                detail.push_str(&msg);
                if !msg.ends_with('\n') {
                    detail.push('\n');
                }
            } else {
                detail.push_str(&format!("error E{:04}: {}\n", d.code as u16, d.message));
            }
        }
        let code = if has_init_fail {
            ErrorCode::UpgradeRecordedCompile as u16
        } else if has_timer_fail {
            ErrorCode::UpgradeTimerInterval as u16
        } else if has_mig_sig {
            ErrorCode::UpgradeMigrationSignature as u16
        } else {
            ErrorCode::UpgradeCompileDiagnostic as u16
        };
        let summary = detail.trim();
        let msg = if summary.is_empty() {
            "candidate source failed to compile".to_string()
        } else {
            summary.to_string()
        };
        report.detail = detail;
        report.refuse(code, "compile", msg);
        return None;
    };
    res.program.ordinal = ordinal;
    Some(UpgradeImage {
        image: res.image,
        service: res.service_idx,
        program: res.program,
        wire: res.wire,
        actor_contexts: res.actor_contexts,
        schema_synthesized: res.schema_synthesized,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary::compile_context::{
        CompileMetadata, write_compile_context, write_compile_metadata,
    };

    #[test]
    fn actor_contexts_codec_round_trips_and_rejects_malformed_inputs() {
        let meta = CompileMetadata {
            token: "_MO_DURABLE_ACTOR".to_string(),
            schema: vec![1, 2, 3],
            tools: Vec::new(),
            timers: Vec::new(),
            types: Vec::new(),
        };
        let meta_bytes = write_compile_metadata(&meta).expect("write meta");
        let (ctx_a, _) = write_compile_context("", &[], Some(&meta_bytes)).expect("ctx a");
        let old_file = crate::binary::compile_context::CompileFile {
            path: "UpgradeOld.Old.mo".to_string(),
            source: b"module UpgradeOld.Old\n".to_vec(),
        };
        let (ctx_b, _) =
            write_compile_context("M.mig", &[old_file], Some(&meta_bytes)).expect("ctx b");

        let mut map = HashMap::new();
        map.insert("Alpha".to_string(), ctx_a.clone());
        map.insert("Beta".to_string(), ctx_b.clone());

        let encoded = encode_actor_contexts(&map).expect("encode");
        let decoded = decode_actor_contexts(&encoded).expect("decode");
        assert_eq!(decoded, map);

        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_actor_contexts(&trailing).is_none());

        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(decode_actor_contexts(&bad_magic).is_none());

        assert!(decode_actor_contexts(&encoded[..encoded.len() - 1]).is_none());

        let mut dup = Vec::new();
        dup.extend_from_slice(ACTOR_CONTEXTS_MAGIC);
        dup.extend_from_slice(&2u32.to_le_bytes());
        for _ in 0..2 {
            dup.extend_from_slice(&5u32.to_le_bytes());
            dup.extend_from_slice(b"Alpha");
            dup.extend_from_slice(&(ctx_a.len() as u32).to_le_bytes());
            dup.extend_from_slice(&ctx_a);
        }
        assert!(decode_actor_contexts(&dup).is_none());
    }

    #[test]
    fn bounded_artifact_readers_enforce_size_and_regular_file_checks() {
        let dir = std::env::temp_dir().join(format!("mo-compile-bounded-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let ok_path = dir.join("ok.bin");
        fs::write(&ok_path, b"hello").expect("write ok");
        assert_eq!(read_bounded_file(&ok_path, 5).expect("read ok"), b"hello");

        let big_path = dir.join("big.bin");
        fs::write(&big_path, b"0123456789").expect("write big");
        assert!(read_bounded_file(&big_path, 5).is_err());
        assert_eq!(read_bounded_diag(&big_path, 5), "01234");

        #[cfg(unix)]
        {
            let link_path = dir.join("link.bin");
            std::os::unix::fs::symlink(&ok_path, &link_path).expect("symlink");
            assert!(read_bounded_file(&link_path, 16).is_err());
            assert!(read_bounded_diag(&link_path, 16).is_empty());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
