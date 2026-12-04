//! Multi-worker HTTP/1.1 server for `api` blocks (`src/tools/api-server.c` parity).
//!
//! Handles `mo serve FILE` when the entry module declares an `api` block:
//! - HTTP/1.1 keep-alive, `Content-Length` & `Transfer-Encoding: chunked` body parsing
//! - Confined static asset mounts (`ETag`, `If-None-Match` 304, `Cache-Control`, MIME types)
//! - CORS headers, worker pool, request/job logging, background scheduled jobs, `--watch` reload
//! - Safe per-worker `mo_vm::Image` execution paired with a shared multi-worker live actor runtime

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener};
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, Timespec, poll};
#[cfg(unix)]
use rustix::io::Errno;

use mo_base::{
    DiagBag, Diagnostic, DisplayMetrics, RenderFormat, SourceMap, Span, TerminalEncoding,
    render_diagnostic_default,
};
use mo_bytecode::{Capability, TypeKind, load as decode_file, types::TypeTable};
use mo_check::{
    LibraryMode, LoadOptions, check_program, default_embedded_library, default_library_root,
    load_bundle_with_library,
};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_API_BODY_BYTES, MO_LIMIT_API_CHUNK_OVERHEAD_BYTES,
    MO_LIMIT_API_HEADER_BYTES, MO_LIMIT_API_HEADERS, MO_LIMIT_API_JOB_PAYLOAD_BYTES,
    MO_LIMIT_API_JOB_POLL_US, MO_LIMIT_API_JOB_QUEUE, MO_LIMIT_API_JOB_RESPONSE_BYTES,
    MO_LIMIT_API_JOB_WORK, MO_LIMIT_API_KEEPALIVE_CONNS, MO_LIMIT_API_KEEPALIVE_IDLE_US,
    MO_LIMIT_API_KEEPALIVE_REQUESTS, MO_LIMIT_API_MCP_BODY_BYTES, MO_LIMIT_API_QUEUE,
    MO_LIMIT_API_READ_US, MO_LIMIT_API_REQUEST_HEAP, MO_LIMIT_API_REQUEST_WORK,
    MO_LIMIT_API_SSE_PUBLISH_PER_RESPONSE, MO_LIMIT_API_SSE_RELAY_BODY_BYTES,
    MO_LIMIT_API_SSE_RELAY_HEADER_BYTES, MO_LIMIT_API_SSE_RELAY_HEADERS, MO_LIMIT_API_TLS_CONNS,
    MO_LIMIT_API_TLS_HANDSHAKE_US, MO_LIMIT_API_WATCH_POLL_US, MO_LIMIT_API_WORKERS,
    MO_LIMIT_API_WORKERS_MAX, MO_LIMIT_API_WRITE_US, MO_LIMIT_HOST_PATH_SIZE,
    MO_LIMIT_MCP_SESSION_ID_BYTES, MO_LIMIT_MCP_SESSIONS, MO_LIMIT_STATIC_FILE_BYTES,
    MO_SOURCE_STACK_SIZE,
};
use mo_host::HostContext;
#[cfg(unix)]
use mo_host::SqlitePool;
use mo_lower::lower_services;
use mo_syntax::{SyntaxKind, parse_module};
use mo_vm::{Image, Limits, Outcome, Process, SharedActorRuntime};

use crate::binary::bundle::read_bundle;
use crate::binary::{hex_encode, sha256_bytes};
#[cfg(unix)]
use crate::client_stream::{ClientStream, TlsServerConfig};
#[cfg(unix)]
use crate::durable_actors::{
    ActorCallAbi, DurableActorHost, DurableActorStartConfig, actor_call_abi,
};
use crate::listener::signals::{install_signal_handlers, is_signalled, reset_signal};
use crate::sse_broker::{
    SseBroker, SsePublishSpec, SseSubscribeSpec, StreamCommit, drain_wake_pipe, encode_http_chunk,
    make_wake_pipe, normalize_topics, validate_publish_spec, validate_subscribe_spec,
};
#[cfg(unix)]
use crate::sse_relay::{RawSseRelayInput, SseRelayPool, SseRelaySpec, validate_relay_spec};
use crate::store::history::read_program_from_file_recovering;
use crate::store_path::{
    inspect_bundle_actors, resolve_durable_actor_stores, resolve_offline_actor_store,
};
use crate::upgrade::bundle::{bundle_from_loaded_program, bundle_from_path_opts};
#[cfg(unix)]
use crate::ws_hub::{WsHub, WsWorkerTask, encode_reply_frame};

const MCP_OPEN_SESSION_HEADER: &str = "X-Mo-Mcp-Session";
const MCP_SESSION_ID_HEADER: &str = "X-Mo-Mcp-Session-Id";
const MCP_MAX_BODY_BYTES: usize = MO_LIMIT_API_MCP_BODY_BYTES as usize;

const UNICODE_METRICS: DisplayMetrics = DisplayMetrics {
    next_grapheme: mo_prim::unicode16::next_grapheme_bytes,
    display_width: mo_prim::unicode16::display_width_bytes,
};

/// Options for running `mo serve` on an `api` block.
pub struct ApiServeOptions<'a> {
    /// Entry `.mo` file path as raw OS bytes (`None` restarts from recorded `program.bundle`).
    pub entry_file: Option<&'a [u8]>,
    /// Optional durable actor selector when restarting without an entry file on a multi-actor folder.
    pub actor: Option<&'a str>,
    /// Optional data / root folder (`--data`, defaults to `.`).
    pub data_dir: Option<&'a Path>,
    /// Optional explicit port (`--port`).
    pub port: Option<u16>,
    /// Optional bind IPv4 address (`--bind`, defaults to `127.0.0.1`).
    pub bind_host: Option<&'a str>,
    /// Optional `--allow-host` authority forwarded to durable actor MCP hosts.
    pub allow_host: Option<&'a str>,
    /// Optional worker count (`--workers`, defaults to `MO_LIMIT_API_WORKERS`).
    pub workers: Option<u32>,
    /// Whether `--watch` hot-reload is enabled.
    pub watch: bool,
    /// Optional explicit library directory (`--lib`).
    pub library: Option<&'a Path>,
    /// Optional path where readiness JSON is written atomically once listening (`--ready-file`).
    pub ready_file: Option<&'a Path>,
    /// Optional directory where `.motrace` flight recordings of failed requests are written (`--record`).
    pub record_dir: Option<&'a Path>,
    /// Optional mode-`0600` Unix domain socket for live control plane (`--admin-socket`).
    pub admin_socket: Option<&'a Path>,
    /// Whether the opt-in `/__mo` developer inspector routes are enabled (`--inspector`).
    pub inspector: bool,
    /// Optional PEM certificate chain and private key (`--tls-cert`, `--tls-key`).
    pub tls: Option<(&'a Path, &'a Path)>,
    /// Whether `--upgrade` was passed for durable actor startup upgrades.
    pub upgrade: bool,
    /// Whether `--adopt` was passed for legacy durable actor store adoption.
    pub adopt: bool,
    /// Optional migration function name (`--migrate`) for durable actor upgrades.
    pub migration: Option<&'a str>,
    /// Whether `--unconfined` was passed for upgrade compile children.
    pub unconfined: bool,
    /// VM limits.
    pub limits: Limits,
    /// Running executable path for confined upgrade compile/check children.
    pub executable: PathBuf,
    /// 32-byte build runtime identity digest.
    pub build_digest: [u8; 32],
}

/// Checks whether the entry module at `entry_path` declares a top-level `api` block
/// (`src/tools/api-server.c:probe_entry_api`).
#[must_use]
pub fn probe_entry_api(entry_path: &[u8]) -> bool {
    let path_str = String::from_utf8_lossy(entry_path).into_owned();
    let mut sources = SourceMap::new();
    let Ok(file_id) = sources.add_file(Path::new(&path_str)) else {
        return false;
    };
    let mut diags = DiagBag::new();
    let Some(parsed) = parse_module(&sources, file_id, &mut diags) else {
        return false;
    };
    let root = parsed.tree.node(parsed.root);
    let Some(items_id) = root.children.get(1).copied().flatten() else {
        return false;
    };
    let items = parsed.tree.node(items_id);
    items
        .children
        .iter()
        .flatten()
        .any(|&child| parsed.tree.node(child).kind == SyntaxKind::Api)
}

/// Checks whether a data directory's recorded program declares a top-level `api` block.
pub fn probe_data_dir_api(data_dir: &Path, actor: Option<&str>) -> Result<bool, String> {
    crate::store_path::refuse_legacy_actor_store(data_dir)?;
    let db_path = resolve_offline_actor_store(data_dir, actor)?;
    let Ok(Some(prog)) = read_program_from_file_recovering(&db_path) else {
        return Ok(false);
    };
    if crate::store_path::uses_retired_service(&prog.bundle) {
        return Err(crate::store_path::RETIRED_STORE_MESSAGE.to_string());
    }
    Ok(inspect_bundle_actors(&prog.bundle).is_some_and(|(has_api, _)| has_api))
}

#[derive(Clone)]
struct ApiStaticMount {
    prefix: String,
    dir: String,
}

#[derive(Clone)]
struct ApiJobMeta {
    name: String,
    has_schedule: bool,
    on_start: bool,
    interval_us: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DurableActorSpec {
    pub(crate) svc_idx: u32,
    pub(crate) actor_name: String,
    pub(crate) module_name: String,
    #[cfg(unix)]
    call_abi: ActorCallAbi,
}

#[derive(Clone)]
pub(crate) struct CompiledApiArtifact {
    pub(crate) id: u64,
    wire: Arc<Vec<u8>>,
    entry_source: String,
    program_sha256: [u8; 32],
    wire_fn: u32,
    job_fn: u32,
    default_port: u16,
    cors: Option<String>,
    statics: Vec<ApiStaticMount>,
    jobs: Vec<ApiJobMeta>,
    mcp_paths: Vec<String>,
    actor_services: Vec<u32>,
    ephemeral_services: Vec<u32>,
    pub(crate) durable_specs: Vec<DurableActorSpec>,
    durable_bundle: Option<(Vec<u8>, [u8; 32])>,
    trace_bundle: Arc<Vec<u8>>,
}

#[derive(Clone)]
pub(crate) struct ApiGeneration {
    artifact: CompiledApiArtifact,
    pub(crate) actors: Option<Arc<SharedActorRuntime>>,
    #[cfg(unix)]
    pub(crate) durable_actors: BTreeMap<u32, Arc<DurableActorHost>>,
}

impl ApiGeneration {
    fn from_artifact(
        artifact: CompiledApiArtifact,
        actors: Option<Arc<SharedActorRuntime>>,
        #[cfg(unix)] durable_actors: BTreeMap<u32, Arc<DurableActorHost>>,
    ) -> Self {
        Self {
            artifact,
            actors,
            #[cfg(unix)]
            durable_actors,
        }
    }
}

impl std::ops::Deref for ApiGeneration {
    type Target = CompiledApiArtifact;

    fn deref(&self) -> &Self::Target {
        &self.artifact
    }
}

#[derive(Clone)]
struct WatchedFile {
    path: PathBuf,
    exists: bool,
    size: u64,
    mtime: Option<SystemTime>,
    changed_during_compile: bool,
}

impl WatchedFile {
    fn snapshot(path: PathBuf) -> Self {
        match std::fs::metadata(&path) {
            Ok(meta) => Self {
                path,
                exists: true,
                size: meta.len(),
                mtime: meta.modified().ok(),
                changed_during_compile: false,
            },
            Err(_) => Self {
                path,
                exists: false,
                size: 0,
                mtime: None,
                changed_during_compile: false,
            },
        }
    }

    fn check_loaded_bytes(&mut self, bytes: &[u8]) {
        #[cfg(unix)]
        let open = || {
            rustix::fs::open(
                &self.path,
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
                rustix::fs::Mode::empty(),
            )
            .map(std::fs::File::from)
            .map_err(std::io::Error::from)
        };
        #[cfg(not(unix))]
        let open = || std::fs::File::open(&self.path);
        let mut disk = Vec::new();
        self.changed_during_compile = self.size != bytes.len() as u64
            || open()
                .and_then(|f| {
                    if !f.metadata()?.is_file() {
                        return Err(std::io::ErrorKind::InvalidInput.into());
                    }
                    f.take(self.size.saturating_add(1)).read_to_end(&mut disk)
                })
                .is_err()
            || disk != bytes;
    }

    fn changed(&self) -> bool {
        let cur = Self::snapshot(self.path.clone());
        self.changed_during_compile
            || cur.exists != self.exists
            || cur.size != self.size
            || cur.mtime != self.mtime
    }
}

fn watch_path(watched: &mut Vec<WatchedFile>, path: &Path, bytes: Option<&[u8]>) {
    let watch = if let Some(index) = watched.iter().position(|w| w.path == path) {
        &mut watched[index]
    } else {
        let index = watched.len();
        watched.push(WatchedFile::snapshot(path.to_path_buf()));
        &mut watched[index]
    };
    if let Some(bytes) = bytes {
        watch.check_loaded_bytes(bytes);
    }
}

fn write_diags_text(sources: &SourceMap, diags: &mut DiagBag, errors: &mut dyn Write) -> i32 {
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
        }
    }
    let _ = errors.flush();
    1
}

fn report_start_error(errors: &mut dyn Write, msg: &str) -> i32 {
    let sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let _ = diags.push(Diagnostic::new(
        ErrorCode::ToolServiceStart,
        Span::NONE,
        msg,
    ));
    write_diags_text(&sources, &mut diags, errors)
}

type ApiCompileResult =
    Result<(CompiledApiArtifact, Vec<WatchedFile>), (i32, Vec<u8>, Vec<WatchedFile>)>;

struct ApiCompileSpec {
    entry_file: Option<Vec<u8>>,
    bundle_bytes: Option<Vec<u8>>,
    compile_context: Option<Vec<u8>>,
    library: Option<PathBuf>,
    limits: Limits,
    gen_id: u64,
    collect_watch: bool,
}

/// Phase A lock-free compilation of an API generation artifact: validates syntax, types,
/// lowering, Core, bytecode, routes, middleware, MCP endpoints, and `UpgradeOld` context
/// without opening any SQLite store or starting/mutating live actors.
fn compile_api_artifact(spec: ApiCompileSpec) -> ApiCompileResult {
    let builder = std::thread::Builder::new()
        .name("mo-api-compile".to_string())
        .stack_size(MO_SOURCE_STACK_SIZE as usize);
    let handle = builder
        .spawn(move || compile_api_inner(spec))
        .map_err(|e| {
            (
                1,
                format!("error E1409: could not prepare the source pipeline stack: {e}\n")
                    .into_bytes(),
                Vec::new(),
            )
        })?;
    handle.join().unwrap_or_else(|_| {
        Err((
            1,
            b"error E1409: api compilation panicked\n".to_vec(),
            Vec::new(),
        ))
    })
}

fn compile_api_inner(spec: ApiCompileSpec) -> ApiCompileResult {
    let ApiCompileSpec {
        entry_file,
        bundle_bytes,
        compile_context,
        library,
        limits,
        gen_id,
        collect_watch,
    } = spec;
    let passed_bundle = bundle_bytes.clone();
    let library = library.as_deref();
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let lib_mode = match library {
        Some(dir) => LibraryMode::Directory(dir.to_path_buf()),
        None => LibraryMode::Embedded {
            library: default_embedded_library(),
            entry_root: default_library_root(),
        },
    };
    let load_opts = LoadOptions {
        library: lib_mode,
        upgrade: false,
        syntax_arena_limit: MO_CLI_CHECK_SIZE as usize,
    };

    let mut watched = Vec::new();
    let (entry_source_str, modules) = if let Some(raw_bundle) = bundle_bytes {
        let Some(parsed) = read_bundle(&raw_bundle) else {
            let _ = diags.push(Diagnostic::new(
                ErrorCode::UpgradeBundleFormat,
                Span::NONE,
                "recorded source bundle is malformed or unreadable",
            ));
            let mut buf = Vec::new();
            let st = write_diags_text(&sources, &mut diags, &mut buf);
            return Err((st, buf, Vec::new()));
        };
        if let Some(entry_f) = parsed.files.iter().find(|f| f.path == parsed.entry) {
            let _ = sources.add_bytes(entry_f.path.as_bytes().to_vec(), entry_f.content.clone());
        }
        for f in &parsed.files {
            if f.path != parsed.entry {
                let _ = sources.add_bytes(f.path.as_bytes().to_vec(), f.content.clone());
            }
        }
        let candidate_file_count = sources.len();
        if let Some(ctx_raw) = compile_context
            && let Some(ctx) = crate::binary::compile_context::read_compile_context(&ctx_raw)
        {
            for f in &ctx.files {
                let _ = sources.add_bytes(f.path.as_bytes().to_vec(), f.source.clone());
            }
        }
        let m = load_bundle_with_library(&mut sources, &load_opts, &mut diags);
        if let Some(ref set) = m {
            for mod_item in &set.modules {
                if mod_item.syntax.span.file < candidate_file_count
                    && (mod_item.name == "UpgradeOld" || mod_item.name.starts_with("UpgradeOld."))
                {
                    let _ = diags.push(Diagnostic::new(
                        ErrorCode::UpgradeBundleFormat,
                        Span::NONE,
                        "candidate declares the reserved UpgradeOld namespace",
                    ));
                }
            }
        }
        (parsed.entry, m)
    } else if let Some(ref entry_raw) = entry_file {
        let mut watch_manifest = |path: &Path, loaded: Option<&[u8]>| {
            watch_path(&mut watched, path, loaded);
        };
        let m = mo_check::load::load_program_with_manifest_observer(
            &mut sources,
            entry_raw,
            &load_opts,
            &[],
            &mut diags,
            collect_watch.then_some(&mut watch_manifest),
        );
        (String::from_utf8_lossy(entry_raw).into_owned(), m)
    } else {
        let _ = diags.push(Diagnostic::new(
            ErrorCode::ToolServiceStart,
            Span::NONE,
            "missing entry source and recorded program bundle",
        ));
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, Vec::new()));
    };

    if collect_watch && let Some(ref entry_raw) = entry_file {
        let entry_p = PathBuf::from(String::from_utf8_lossy(entry_raw).into_owned());
        watch_path(&mut watched, &entry_p, None);
        for idx in 0..sources.len() {
            if let Some(f) = sources.get(idx) {
                let p = PathBuf::from(f.path_lossy().as_ref());
                if p.is_file() || p == entry_p {
                    watch_path(&mut watched, &p, Some(f.bytes()));
                }
            }
        }
    }

    let Some(modules) = modules else {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    };
    if diags.has_any() {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    }

    let Some(program) = check_program(Some(&sources), modules, &mut diags) else {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    };
    if diags.has_any() {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    }

    let Some(entry_api) = program.apis.iter().find(|a| a.module.0 == 0) else {
        let _ = diags.push(
            Diagnostic::new(
                ErrorCode::ApiBlock,
                Span::NONE,
                "the entry module declares no api block",
            )
            .with_reason("Serve an entry module that declares an api block (reference 11.6)."),
        );
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    };

    let Some(lowered) = lower_services(&program, Some(&sources), &mut diags) else {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    };
    if diags.has_any() {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    }

    let services_opt = (!lowered.services.items.is_empty()).then_some(&lowered.services);
    if !check_program_services(&lowered.arena, &lowered.program, services_opt, &mut diags) {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    }
    let Some(wire) = compile_services(&lowered.arena, &lowered.program, services_opt, &mut diags)
    else {
        let mut buf = Vec::new();
        let st = write_diags_text(&sources, &mut diags, &mut buf);
        return Err((st, buf, watched));
    };

    let file = match decode_file(&wire) {
        Ok(f) => f,
        Err(e) => {
            let _ = diags.push(
                Diagnostic::new(
                    ErrorCode::ToolPipeline,
                    Span::NONE,
                    "compiled api bytecode failed to load",
                )
                .with_primary_text(e.reason),
            );
            let mut buf = Vec::new();
            let st = write_diags_text(&sources, &mut diags, &mut buf);
            return Err((st, buf, watched));
        }
    };

    // Validate Image::init before accepting the generation.
    let img = match Image::init(file, limits) {
        Ok(i) => i,
        Err(boxed) => {
            let msg = format!("bug: {}\n", boxed.1.reason).into_bytes();
            return Err((70, msg, watched));
        }
    };

    let mod_name = &program.modules.modules[0].name;
    let wire_name = format!("{mod_name}.%api.wire");
    let job_name = format!("{mod_name}.%api.job");
    let mut wire_fn = None;
    let mut job_fn = None;
    for (idx, f) in img.file().functions.iter().enumerate() {
        let nm = img.file().string(f.name);
        if nm == wire_name {
            wire_fn = Some(idx as u32);
        }
        if nm == job_name {
            job_fn = Some(idx as u32);
        }
    }
    let (Some(wire_fn), Some(job_fn)) = (wire_fn, job_fn) else {
        return Err((
            1,
            b"error E1409: compiled api bytecode missing wire/job dispatchers\n".to_vec(),
            watched,
        ));
    };

    let wire = Arc::new(wire);
    let actor_services: Vec<u32> = entry_api.actors.iter().map(|a| a.service_index.0).collect();
    let mut durable_specs = Vec::new();
    let mut ephemeral_services = Vec::new();

    for &svc_idx in &actor_services {
        if mo_vm::is_durable_actor_service(img.file(), svc_idx as usize) {
            let svc = &program.services[svc_idx as usize];
            let module_name = program.modules.module(svc.module).name.clone();
            let actor_name = svc
                .actor_symbol
                .map(|sym| program.interfaces.symbol(sym).name.clone())
                .unwrap_or_else(|| module_name.clone());
            #[cfg(unix)]
            let call_abi = actor_call_abi(img.file(), svc_idx).ok_or_else(|| {
                (
                    1,
                    b"error E1409: durable actor call schema is invalid\n".to_vec(),
                    watched.clone(),
                )
            })?;
            durable_specs.push(DurableActorSpec {
                svc_idx,
                actor_name,
                module_name,
                #[cfg(unix)]
                call_abi,
            });
        } else if !ephemeral_services.contains(&svc_idx) {
            ephemeral_services.push(svc_idx);
        }
    }

    let trace_bundle = passed_bundle
        .as_ref()
        .cloned()
        .or_else(|| {
            bundle_from_loaded_program(&program.modules, &sources, true, false, &mut DiagBag::new())
                .map(|(bundle, _)| bundle)
        })
        .unwrap_or_default();
    let durable_bundle = if durable_specs.is_empty() {
        None
    } else if let Some(b) = passed_bundle {
        let digest = sha256_bytes(&b);
        Some((b, digest))
    } else if entry_file.is_some() {
        match bundle_from_loaded_program(&program.modules, &sources, true, false, &mut diags) {
            Some(pair) => Some(pair),
            None => {
                let mut buf = Vec::new();
                let st = write_diags_text(&sources, &mut diags, &mut buf);
                return Err((st, buf, watched));
            }
        }
    } else {
        None
    };

    let artifact = {
        let digest = sha256_bytes(wire.as_slice());
        CompiledApiArtifact {
            id: gen_id,
            entry_source: entry_source_str,
            trace_bundle: Arc::new(trace_bundle),
            program_sha256: digest,
            wire,
            wire_fn,
            job_fn,
            default_port: entry_api.port,
            cors: entry_api.cors.clone(),
            statics: entry_api
                .statics
                .iter()
                .map(|s| ApiStaticMount {
                    prefix: s.prefix.clone(),
                    dir: s.dir.clone(),
                })
                .collect(),
            jobs: entry_api
                .jobs
                .iter()
                .map(|j| ApiJobMeta {
                    name: j.name.clone(),
                    has_schedule: j.has_schedule,
                    on_start: j.on_start,
                    interval_us: j.interval_us,
                })
                .collect(),
            mcp_paths: entry_api.mcps.iter().map(|m| m.path.clone()).collect(),
            actor_services,
            ephemeral_services,
            durable_specs,
            durable_bundle,
        }
    };
    Ok((artifact, watched))
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    http_1_1: bool,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

const fn status_allows_sse_publish(status_code: i64) -> bool {
    matches!(status_code, 200..300 | 302 | 303 | 307 | 308)
}

fn status_reason_phrase(code: i64) -> &'static str {
    match code {
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Response",
    }
}

fn has_ctl_bytes(s: &[u8], allow_tab: bool) -> bool {
    s.iter()
        .any(|&c| c == 0x7f || (c < 0x20 && !(allow_tab && c == b'\t')))
}

#[cfg(unix)]
fn send_json_status(
    stream: &mut ClientStream,
    code: i64,
    err_code: &str,
    cors: Option<&str>,
    keep_alive: bool,
    is_head: bool,
) -> bool {
    let payload = format!("{{\"error\":\"{err_code}\"}}");
    let mut head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        status_reason_phrase(code),
        payload.len()
    );
    if let Some(c) = cors
        && !c.is_empty()
    {
        head.push_str("Access-Control-Allow-Origin: ");
        head.push_str(c);
        head.push_str("\r\n");
    }
    head.push_str(if keep_alive {
        "Connection: keep-alive\r\n\r\n"
    } else {
        "Connection: close\r\n\r\n"
    });
    if stream.write_all(head.as_bytes()).is_err() {
        return false;
    }
    if !is_head && stream.write_all(payload.as_bytes()).is_err() {
        return false;
    }
    stream.flush().is_ok()
}

#[cfg(unix)]
fn read_http_request(
    stream: &mut ClientStream,
    buf: &mut Vec<u8>,
    deadline: Instant,
    mcp_paths: &[String],
) -> Result<ParsedHttpRequest, i32> {
    let header_limit = MO_LIMIT_API_HEADER_BYTES as usize;
    let mut tmp = [0u8; 8192];

    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= header_limit {
            return Err(431);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(408);
        }
        let _ = stream.set_read_timeout(Some(rem.min(Duration::from_millis(200))));
        match stream.read(&mut tmp) {
            Ok(0) => return Err(if buf.is_empty() { -1 } else { 400 }),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(408);
                }
            }
            Err(_) => return Err(400),
        }
    };

    let header_bytes = &buf[..header_end];
    let first_crlf = header_bytes
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(header_bytes.len());
    let req_line = &header_bytes[..first_crlf];
    let sp1 = req_line.iter().position(|&b| b == b' ').ok_or(400)?;
    if sp1 == 0 {
        return Err(400);
    }
    let after_m = &req_line[sp1 + 1..];
    let sp2 = after_m.iter().position(|&b| b == b' ').ok_or(400)?;
    if sp2 == 0 {
        return Err(400);
    }
    let method_b = &req_line[..sp1];
    let target_b = &after_m[..sp2];
    let ver_b = &after_m[sp2 + 1..];
    let http_1_1 = if ver_b == b"HTTP/1.1" {
        true
    } else if ver_b == b"HTTP/1.0" {
        false
    } else {
        return Err(400);
    };
    if method_b.iter().any(|&c| c <= 0x20 || c >= 0x7f) || has_ctl_bytes(target_b, false) {
        return Err(400);
    }
    let method = std::str::from_utf8(method_b).map_err(|_| 400)?.to_string();
    let target = std::str::from_utf8(target_b).map_err(|_| 400)?.to_string();
    let target_path = target.split('?').next().unwrap_or(&target);
    let body_limit = if mcp_paths.iter().any(|p| p == target_path) {
        MCP_MAX_BODY_BYTES
    } else {
        MO_LIMIT_API_BODY_BYTES as usize
    };

    let mut headers = Vec::new();
    let mut has_cl = false;
    let mut is_chunked = false;
    let mut content_length = 0usize;

    let mut pos = first_crlf + 2;
    while pos < header_bytes.len() {
        let eol = header_bytes[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .map_or(header_bytes.len(), |off| pos + off);
        let line = &header_bytes[pos..eol];
        let colon = line.iter().position(|&b| b == b':').ok_or(400)?;
        if colon == 0 {
            return Err(400);
        }
        let name_b = &line[..colon];
        if name_b.iter().any(|&c| c <= 0x20 || c >= 0x7f) {
            return Err(400);
        }
        let mut val_b = &line[colon + 1..];
        while let Some(&b) = val_b.first() {
            if b == b' ' || b == b'\t' {
                val_b = &val_b[1..];
            } else {
                break;
            }
        }
        while let Some(&b) = val_b.last() {
            if b == b' ' || b == b'\t' {
                val_b = &val_b[..val_b.len() - 1];
            } else {
                break;
            }
        }
        if has_ctl_bytes(val_b, true) {
            return Err(400);
        }
        let name = std::str::from_utf8(name_b).map_err(|_| 400)?.to_string();
        let value = std::str::from_utf8(val_b).map_err(|_| 400)?.to_string();
        if headers.len() >= MO_LIMIT_API_HEADERS as usize {
            return Err(431);
        }
        if name.eq_ignore_ascii_case("content-length") {
            if is_chunked || value.is_empty() {
                return Err(400);
            }
            let parsed = value.parse::<usize>().map_err(|_| 400)?;
            if parsed > body_limit {
                return Err(413);
            }
            if has_cl && parsed != content_length {
                return Err(400);
            }
            has_cl = true;
            content_length = parsed;
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if has_cl || is_chunked || !value.eq_ignore_ascii_case("chunked") {
                return Err(400);
            }
            is_chunked = true;
        }
        headers.push((name, value));
        pos = eol + 2;
    }

    // Consume header block + CRLFCRLF.
    buf.drain(..header_end + 4);

    let mut body = Vec::new();
    if is_chunked {
        let mut overhead = 0usize;
        loop {
            let line_end = loop {
                if let Some(p) = buf.windows(2).position(|w| w == b"\r\n") {
                    break p;
                }
                if buf.len() > 1024 {
                    return Err(400);
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(408);
                }
                let _ = stream.set_read_timeout(Some(rem.min(Duration::from_millis(200))));
                match stream.read(&mut tmp) {
                    Ok(0) => return Err(400),
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if Instant::now() >= deadline {
                            return Err(408);
                        }
                    }
                    Err(_) => return Err(400),
                }
            };
            overhead = overhead.saturating_add(line_end + 4);
            if overhead > MO_LIMIT_API_CHUNK_OVERHEAD_BYTES as usize {
                return Err(413);
            }
            let size_line = &buf[..line_end];
            let hex_part = match size_line.iter().position(|&b| b == b';') {
                Some(sc) => &size_line[..sc],
                None => size_line,
            };
            let hex_str = std::str::from_utf8(hex_part).map_err(|_| 400)?;
            if hex_str.is_empty() {
                return Err(400);
            }
            let chunk_sz = usize::from_str_radix(hex_str, 16).map_err(|_| 400)?;
            buf.drain(..line_end + 2);
            if chunk_sz == 0 {
                // Consume trailer lines up to empty CRLF.
                let mut trailer_bytes = 0usize;
                loop {
                    let teol = loop {
                        if let Some(p) = buf.windows(2).position(|w| w == b"\r\n") {
                            break p;
                        }
                        if trailer_bytes + buf.len() > header_limit {
                            return Err(431);
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return Err(408);
                        }
                        let _ = stream.set_read_timeout(Some(rem.min(Duration::from_millis(200))));
                        match stream.read(&mut tmp) {
                            Ok(0) => return Err(400),
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                            {
                                if Instant::now() >= deadline {
                                    return Err(408);
                                }
                            }
                            Err(_) => return Err(400),
                        }
                    };
                    if teol == 0 {
                        buf.drain(..2);
                        break;
                    }
                    let tline = &buf[..teol];
                    if !tline.contains(&b':') || tline[0] == b':' || has_ctl_bytes(tline, true) {
                        return Err(400);
                    }
                    trailer_bytes += teol + 2;
                    if trailer_bytes > header_limit {
                        return Err(431);
                    }
                    buf.drain(..teol + 2);
                }
                break;
            }
            if body.len().saturating_add(chunk_sz) > body_limit {
                return Err(413);
            }
            while buf.len() < chunk_sz + 2 {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(408);
                }
                let _ = stream.set_read_timeout(Some(rem.min(Duration::from_millis(200))));
                match stream.read(&mut tmp) {
                    Ok(0) => return Err(400),
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        if Instant::now() >= deadline {
                            return Err(408);
                        }
                    }
                    Err(_) => return Err(400),
                }
            }
            if &buf[chunk_sz..chunk_sz + 2] != b"\r\n" {
                return Err(400);
            }
            body.extend_from_slice(&buf[..chunk_sz]);
            buf.drain(..chunk_sz + 2);
        }
    } else if content_length > 0 {
        while buf.len() < content_length {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(408);
            }
            let _ = stream.set_read_timeout(Some(rem.min(Duration::from_millis(200))));
            match stream.read(&mut tmp) {
                Ok(0) => return Err(400),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(408);
                    }
                }
                Err(_) => return Err(400),
            }
        }
        body.extend_from_slice(&buf[..content_length]);
        buf.drain(..content_length);
    }

    Ok(ParsedHttpRequest {
        method,
        target,
        http_1_1,
        headers,
        body,
    })
}

fn static_mime_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".webmanifest") {
        "application/manifest+json"
    } else if lower.ends_with(".mjs") || lower.ends_with(".js") {
        "text/javascript; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".html") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".json") || lower.ends_with(".map") {
        "application/json"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpeg") || lower.ends_with(".jpg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".ico") {
        "image/x-icon"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else if lower.ends_with(".woff") {
        "font/woff"
    } else if lower.ends_with(".txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

fn is_fingerprint_token(s: &str) -> bool {
    if !(8..=64).contains(&s.len()) {
        return false;
    }
    let mut has_digit = false;
    let mut has_alpha = false;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            has_digit = true;
        } else if b.is_ascii_alphabetic() {
            has_alpha = true;
        } else if b != b'_' {
            return false;
        }
    }
    has_digit && has_alpha
}

fn is_fingerprinted_asset(path: &str) -> bool {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    let Some(last_dot) = leaf.rfind('.') else {
        return false;
    };
    if last_dot == 0 {
        return false;
    }
    let stem = &leaf[..last_dot];
    if let Some(prev_dot) = stem.rfind('.')
        && is_fingerprint_token(&stem[prev_dot + 1..])
    {
        return true;
    }
    if let Some(last_dash) = stem.rfind('-')
        && is_fingerprint_token(&stem[last_dash + 1..])
    {
        return true;
    }
    false
}

fn decode_static_subpath(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.starts_with('/') || raw.ends_with('/') {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if out.len() + 1 >= MO_LIMIT_HOST_PATH_SIZE as usize {
            return None;
        }
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let byte = ((hi << 4) | lo) as u8;
            if byte == 0 {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    let s = String::from_utf8(out).ok()?;
    if s.is_empty() || s.starts_with('/') || s.ends_with('/') || s.contains('\\') {
        return None;
    }
    for seg in s.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
    }
    Some(s)
}

fn etag_matches(req: &ParsedHttpRequest, etag: &str) -> bool {
    for (k, v) in &req.headers {
        if !k.eq_ignore_ascii_case("if-none-match") {
            continue;
        }
        for part in v.split(',') {
            let trimmed = part.trim();
            if trimmed == "*" {
                return true;
            }
            let stripped = trimmed.strip_prefix("W/").unwrap_or(trimmed);
            if stripped == etag {
                return true;
            }
        }
    }
    false
}

#[cfg(unix)]
fn try_serve_static_asset(
    generation: &ApiGeneration,
    data_dir: &Path,
    req: &ParsedHttpRequest,
    req_path: &str,
    keep_alive: bool,
    stream: &mut ClientStream,
) -> Option<(i32, bool)> {
    if generation.statics.is_empty() {
        return None;
    }
    if generation.cors.is_some() && req.method.eq_ignore_ascii_case("OPTIONS") {
        return None;
    }
    let mut matched: Option<(&ApiStaticMount, &str)> = None;
    for m in &generation.statics {
        if req_path == m.prefix {
            matched = Some((m, ""));
            break;
        }
        if m.prefix == "/" && req_path.starts_with('/') {
            matched = Some((m, &req_path[1..]));
            break;
        }
        if let Some(rest) = req_path.strip_prefix(&m.prefix)
            && let Some(sub) = rest.strip_prefix('/')
        {
            matched = Some((m, sub));
            break;
        }
    }
    let (mount, raw_sub) = matched?;
    let is_get = req.method.eq_ignore_ascii_case("GET");
    let is_head = req.method.eq_ignore_ascii_case("HEAD");
    if !is_get && !is_head {
        let ok = send_json_status(
            stream,
            405,
            "method_not_allowed",
            generation.cors.as_deref(),
            keep_alive,
            false,
        );
        return Some((405, ok));
    }
    let Some(subpath) = decode_static_subpath(raw_sub) else {
        let ok = send_json_status(
            stream,
            404,
            "not_found",
            generation.cors.as_deref(),
            keep_alive,
            is_head,
        );
        return Some((404, ok));
    };
    let Some((mut file, file_size, mtime_sec, mtime_nsec)) =
        mo_host::open_confined_file(data_dir, &mount.dir, &subpath)
    else {
        let ok = send_json_status(
            stream,
            404,
            "not_found",
            generation.cors.as_deref(),
            keep_alive,
            is_head,
        );
        return Some((404, ok));
    };
    if file_size > MO_LIMIT_STATIC_FILE_BYTES {
        let ok = send_json_status(
            stream,
            404,
            "not_found",
            generation.cors.as_deref(),
            keep_alive,
            is_head,
        );
        return Some((404, ok));
    }
    let etag = format!(
        "\"{:x}-{:x}-{:x}\"",
        file_size, mtime_sec as u64, mtime_nsec as u64
    );
    let cache_ctl = if is_fingerprinted_asset(&subpath) {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=0, must-revalidate"
    };
    let not_modified = etag_matches(req, &etag);
    let code = if not_modified { 304 } else { 200 };
    let mut head = format!("HTTP/1.1 {code} {}\r\n", status_reason_phrase(code));
    if !not_modified {
        head.push_str("Content-Type: ");
        head.push_str(static_mime_type(&subpath));
        head.push_str("\r\n");
    }
    head.push_str("ETag: ");
    head.push_str(&etag);
    head.push_str("\r\nCache-Control: ");
    head.push_str(cache_ctl);
    head.push_str("\r\nX-Content-Type-Options: nosniff\r\n");
    if let Some(ref c) = generation.cors
        && !c.is_empty()
    {
        head.push_str("Access-Control-Allow-Origin: ");
        head.push_str(c);
        head.push_str("\r\n");
    }
    if !not_modified {
        head.push_str(&format!("Content-Length: {file_size}\r\n"));
    }
    head.push_str(if keep_alive {
        "Connection: keep-alive\r\n\r\n"
    } else {
        "Connection: close\r\n\r\n"
    });
    let mut sent = stream.write_all(head.as_bytes()).is_ok();
    if sent && !not_modified && !is_head && file_size > 0 {
        let mut buf = [0u8; 16384];
        let mut rem = file_size;
        while rem > 0 {
            let want = (rem as usize).min(buf.len());
            match file.read(&mut buf[..want]) {
                Ok(0) => {
                    sent = false;
                    break;
                }
                Ok(n) => {
                    if stream.write_all(&buf[..n]).is_err() {
                        sent = false;
                        break;
                    }
                    rem -= n as u64;
                }
                Err(_) => {
                    sent = false;
                    break;
                }
            }
        }
    }
    if sent {
        sent = stream.flush().is_ok();
    }
    Some((code as i32, sent))
}

fn sanitize_header(bytes: &[u8], is_name: bool) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b == b'\r' || b == b'\n' || b == 0 {
            continue;
        }
        if is_name && (b <= 0x20 || b >= 0x7f || b == b':') {
            continue;
        }
        out.push(b as char);
    }
    out
}

fn format_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Civil date conversion (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(unix)]
struct HttpConn {
    stream: ClientStream,
    peer_ip: Option<String>,
    buf: Vec<u8>,
    req_idx: u64,
    idle_deadline: Instant,
}

#[cfg(unix)]
fn wake_poller(wake_write: &OwnedFd) {
    let _ = rustix::io::write(wake_write, &[1u8]);
}

#[cfg(unix)]
/// One recent failed-request `.motrace` recording retained in memory.
pub struct RecentTraceEntry {
    pub id: u64,
    pub timestamp_us: u64,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub reason: String,
    pub trace_bytes: Vec<u8>,
}

enum StagedApi {
    Compiled(Box<CompiledApiArtifact>),
    Ready(Arc<ApiGeneration>),
}

struct DispatchGateState {
    in_flight: usize,
    quiescing: bool,
    staged: Option<StagedApi>,
}

struct DispatchGate {
    state: Mutex<DispatchGateState>,
    cv: Condvar,
}

impl DispatchGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(DispatchGateState {
                in_flight: 0,
                quiescing: false,
                staged: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn enter(&self) -> DispatchGuard<'_> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while st.quiescing {
            st = self
                .cv
                .wait(st)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        st.in_flight += 1;
        DispatchGuard { gate: self }
    }

    fn exit(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.in_flight = st.in_flight.saturating_sub(1);
        if st.in_flight == 0 {
            self.cv.notify_all();
        }
    }

    fn try_stage(&self, next_artifact: CompiledApiArtifact) -> Result<(), String> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.quiescing || st.staged.is_some() {
            return Err("another upgrade or reload is already in progress".to_string());
        }
        st.staged = Some(StagedApi::Compiled(Box::new(next_artifact)));
        Ok(())
    }

    fn take_staged(&self) -> Option<StagedApi> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .staged
            .take()
    }

    fn stage_ready(&self, generation: ApiGeneration) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .staged = Some(StagedApi::Ready(Arc::new(generation)));
    }

    fn begin_quiesce(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while st.quiescing {
            st = self
                .cv
                .wait(st)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        st.quiescing = true;
    }

    fn begin_quiesce_and_wait(&self) -> Result<QuiesceFinishGuard<'_>, String> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while st.quiescing {
            st = self
                .cv
                .wait(st)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if st.staged.is_some() {
            return Err("another upgrade or reload is already staged".to_string());
        }
        st.quiescing = true;
        let deadline =
            Instant::now() + Duration::from_micros(mo_def::limits::MO_LIMIT_UPGRADE_QUIESCE_US);
        while st.in_flight > 0 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                st.quiescing = false;
                self.cv.notify_all();
                return Err("timed out waiting for in-flight api requests to quiesce".to_string());
            }
            let (guard, _) = self
                .cv
                .wait_timeout(st, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st = guard;
        }
        Ok(QuiesceFinishGuard { gate: self })
    }

    fn in_flight(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .in_flight
    }

    fn finish_quiesce(&self, clear_staged: bool) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if clear_staged {
            st.staged = None;
        }
        st.quiescing = false;
        self.cv.notify_all();
    }
}

struct QuiesceFinishGuard<'a> {
    gate: &'a DispatchGate,
}

impl Drop for QuiesceFinishGuard<'_> {
    fn drop(&mut self) {
        self.gate.finish_quiesce(false);
    }
}

struct DispatchGuard<'a> {
    gate: &'a DispatchGate,
}

impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        self.gate.exit();
    }
}

struct PoolUpgradeSync {
    pool: OnceLock<Weak<WorkerPool>>,
}

impl PoolUpgradeSync {
    fn new() -> Self {
        Self {
            pool: OnceLock::new(),
        }
    }
}

impl crate::protocol::server::UpgradeSync for PoolUpgradeSync {
    fn prepare(&self, bundle: &[u8], context: &[u8], actor: Option<&str>) -> Result<(), String> {
        let Some(pool) = self.pool.get().and_then(Weak::upgrade) else {
            return Ok(());
        };
        let permit = pool
            .reserve_reload()
            .ok_or("another API reload is in progress")?;
        pool.stage_bundle(bundle, (!context.is_empty()).then_some(context), actor)?;
        // The actor thread now owns the staged generation through commit or abort.
        std::mem::forget(permit);
        Ok(())
    }

    fn begin_quiesce(&self) {
        if let Some(pool) = self.pool.get().and_then(Weak::upgrade) {
            pool.dispatch_gate.begin_quiesce();
        }
    }

    fn in_flight(&self) -> usize {
        self.pool
            .get()
            .and_then(Weak::upgrade)
            .map_or(0, |pool| pool.dispatch_gate.in_flight())
    }

    fn prepare_activation(&self) -> Result<(), String> {
        let Some(pool) = self.pool.get().and_then(Weak::upgrade) else {
            return Err("API host stopped before upgrade activation".into());
        };
        pool.prepare_staged_bundle()
    }

    fn commit(&self) {
        if let Some(pool) = self.pool.get().and_then(Weak::upgrade) {
            pool.commit_staged_bundle();
        }
    }

    fn abort(&self) {
        if let Some(pool) = self.pool.get().and_then(Weak::upgrade) {
            pool.dispatch_gate.finish_quiesce(true);
            pool.reload_pending.store(false, Ordering::Release);
        }
    }
}

#[cfg(unix)]
struct QueuedJob {
    generation: u64,
    name: String,
    payload: Vec<u8>,
}

#[cfg(unix)]
struct WorkerQueueState {
    conns: VecDeque<HttpConn>,
    ws_tasks: VecDeque<WsWorkerTask>,
    next_kind: usize,
    stopping: bool,
}

#[cfg(unix)]
#[derive(Clone)]
struct DurableHostSettings {
    authorities: Vec<String>,
    upgrade_sync: Arc<dyn crate::protocol::server::UpgradeSync>,
    on_stop_wake: Arc<dyn Fn() + Send + Sync>,
    unconfined: bool,
    executable: PathBuf,
    build_digest: [u8; 32],
}

pub(crate) struct WorkerPool {
    self_weak: Weak<WorkerPool>,
    pub(crate) active_gen: Mutex<Arc<ApiGeneration>>,
    dispatch_gate: DispatchGate,
    reload_pending: AtomicBool,
    #[cfg(unix)]
    queue: Mutex<WorkerQueueState>,
    #[cfg(unix)]
    keepalive_inbox: Mutex<Vec<HttpConn>>,
    keepalive_count: AtomicUsize,
    #[cfg(unix)]
    job_tx: SyncSender<QueuedJob>,
    #[cfg(unix)]
    job_rx: Mutex<Receiver<QueuedJob>>,
    #[cfg(unix)]
    wake_write: Arc<OwnedFd>,
    queue_cv: Condvar,
    job_cv: Condvar,
    sse_broker: SseBroker,
    #[cfg(unix)]
    sse_relay: SseRelayPool,
    #[cfg(unix)]
    ws_hub: Arc<WsHub>,
    mcp_sessions: Mutex<VecDeque<(String, String)>>,
    mcp_authorities: Vec<String>,
    stopping: AtomicBool,
    pub(crate) data_dir: PathBuf,
    pub(crate) bound_bind: String,
    pub(crate) bound_port: u16,
    library: Option<PathBuf>,
    limits: Limits,
    #[cfg(unix)]
    durable_cfg: OnceLock<DurableHostSettings>,
    log_mutex: Mutex<()>,
    pub(crate) recent_traces: Mutex<VecDeque<RecentTraceEntry>>,
    record_dir: Option<PathBuf>,
    trace_counter: AtomicU64,
    pub(crate) telemetry: Mutex<crate::api_admin::ApiTelemetry>,
    pub(crate) inspector_enabled: bool,
    gen_counter: AtomicU64,
}

#[cfg(unix)]
fn worker_env_vars(pool: &WorkerPool) -> Vec<(String, String)> {
    let mut env_vars: Vec<(String, String)> = std::env::vars().collect();
    if !env_vars.iter().any(|(k, _)| k == "MO_SERVE_BIND") {
        env_vars.push(("MO_SERVE_BIND".to_string(), pool.bound_bind.clone()));
    }
    if !env_vars.iter().any(|(k, _)| k == "MO_SERVE_PORT") {
        env_vars.push(("MO_SERVE_PORT".to_string(), pool.bound_port.to_string()));
    }
    env_vars
}

#[cfg(unix)]
struct ReloadPermit<'a>(&'a AtomicBool);

#[cfg(unix)]
impl Drop for ReloadPermit<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(unix)]
type SpecReloadResult = Result<(u64, Vec<String>, Vec<WatchedFile>), (Vec<u8>, Vec<WatchedFile>)>;

#[cfg(unix)]
impl WorkerPool {
    fn reserve_reload(&self) -> Option<ReloadPermit<'_>> {
        self.reload_pending
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()?;
        Some(ReloadPermit(&self.reload_pending))
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed) || is_signalled()
    }

    pub(crate) fn current_gen(&self) -> Arc<ApiGeneration> {
        self.active_gen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn enter_dispatch(&self) -> DispatchGuard<'_> {
        self.dispatch_gate.enter()
    }

    pub(crate) fn parked_keepalive_count(&self) -> usize {
        self.keepalive_count.load(Ordering::Relaxed)
    }

    pub(crate) fn sse_client_count(&self) -> usize {
        self.sse_broker.active_client_count()
    }

    pub(crate) fn ws_client_count(&self) -> usize {
        self.ws_hub.active_client_count()
    }

    pub(crate) fn stopped_actor_exit_code(&self) -> Option<i32> {
        let generation = self.current_gen();
        generation
            .durable_actors
            .values()
            .find_map(|h| h.exit_code())
    }

    fn has_mcp_session(&self, path: &str, sid: &str) -> bool {
        let guard = self
            .mcp_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.iter().any(|(p, s)| p == path && s == sid)
    }

    fn open_mcp_session(&self, path: &str) -> Option<String> {
        let mut raw = [0u8; MO_LIMIT_MCP_SESSION_ID_BYTES as usize / 2];
        getrandom::fill(&mut raw).ok()?;
        let sid = hex_encode(&raw);
        let mut guard = self
            .mcp_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MO_LIMIT_MCP_SESSIONS as usize {
            guard.pop_front();
        }
        guard.push_back((path.to_string(), sid.clone()));
        Some(sid)
    }

    fn close_mcp_session(&self, path: &str, sid: &str) {
        let mut guard = self
            .mcp_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|(p, s)| p != path || s != sid);
    }

    fn enqueue_spawned_jobs(&self, jobs: Vec<QueuedJob>) {
        if jobs.is_empty() || self.is_stopping() {
            return;
        }
        let mut pushed_any = false;
        for job in jobs {
            match self.job_tx.try_send(job) {
                Ok(()) => pushed_any = true,
                Err(TrySendError::Full(dropped)) | Err(TrySendError::Disconnected(dropped)) => {
                    let _g = self
                        .log_mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    eprintln!(
                        "mo serve: job: {} {} dropped queue_full",
                        format_utc_now(),
                        dropped.name
                    );
                }
            }
        }
        if pushed_any {
            let _g = self
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.queue_cv.notify_one();
        }
    }

    fn stream_commit(&self, jobs: Vec<QueuedJob>) -> Option<StreamCommit> {
        if jobs.is_empty() {
            return None;
        }
        let pool = self.self_weak.clone();
        Some(Box::new(move || {
            if let Some(pool) = pool.upgrade() {
                pool.enqueue_spawned_jobs(jobs);
            }
        }))
    }

    fn enqueue_ws_task(&self, task: WsWorkerTask) {
        let mut guard = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.stopping {
            guard.ws_tasks.push_back(task);
            self.queue_cv.notify_one();
        }
    }

    fn try_pop_queued_job(&self) -> Option<QueuedJob> {
        self.job_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .try_recv()
            .ok()
    }

    pub(crate) fn collect_existing_durable(
        generation: &ApiGeneration,
    ) -> BTreeMap<String, Arc<DurableActorHost>> {
        let mut map = BTreeMap::new();
        for host in generation.durable_actors.values() {
            map.insert(
                format!("{}.{}", host.module_name(), host.actor_name()),
                Arc::clone(host),
            );
        }
        map
    }

    /// Phase A for `mo push`: compiles the candidate bundle into a pure [`CompiledApiArtifact`]
    /// without mutating or snapshotting live actor runtimes or opening SQLite stores.
    pub(crate) fn stage_bundle(
        &self,
        bundle_bytes: &[u8],
        context_bytes: Option<&[u8]>,
        actor: Option<&str>,
    ) -> Result<(), String> {
        let next_id = self.gen_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let (artifact, _) = compile_api_artifact(ApiCompileSpec {
            entry_file: None,
            bundle_bytes: Some(bundle_bytes.to_vec()),
            compile_context: context_bytes.map(<[u8]>::to_vec),
            library: self.library.clone(),
            limits: self.limits,
            gen_id: next_id,
            collect_watch: false,
        })
        .map_err(|(_, diag, _)| String::from_utf8_lossy(&diag).trim().to_string())?;
        check_durable_reload(&self.current_gen(), &artifact.durable_specs, actor)?;
        self.dispatch_gate.try_stage(artifact)
    }

    /// Complete fallible runtime setup after requests drain and before the store can commit.
    fn prepare_staged_bundle(&self) -> Result<(), String> {
        let Some(StagedApi::Compiled(artifact)) = self.dispatch_gate.take_staged() else {
            return Err("no compiled API candidate is staged".into());
        };
        let prev = self.current_gen();
        let exported = prev
            .actors
            .as_ref()
            .map(|rt| rt.export_states())
            .unwrap_or_default();
        let existing = Self::collect_existing_durable(&prev);
        let mut durable_actors = BTreeMap::new();
        for spec in &artifact.durable_specs {
            let name = format!("{}.{}", spec.module_name, spec.actor_name);
            let host = existing
                .get(&name)
                .ok_or_else(|| format!("durable actor `{name}` has no running host"))?;
            durable_actors.insert(spec.svc_idx, Arc::clone(host));
        }
        let next_actors = if artifact.ephemeral_services.is_empty() {
            None
        } else {
            Some(
                SharedActorRuntime::start_with_states(
                    Arc::clone(&artifact.wire),
                    self.limits,
                    artifact.ephemeral_services.clone(),
                    exported,
                )
                .map_err(|err| format!("staged actor activation failed: {err}"))?,
            )
        };
        let next = ApiGeneration::from_artifact(*artifact, next_actors, durable_actors);
        run_start_jobs(self, &next)?;
        self.dispatch_gate.stage_ready(next);
        Ok(())
    }

    /// The actor store has committed; only the infallible descriptor and generation swap remains.
    fn commit_staged_bundle(&self) {
        let _permit = ReloadPermit(&self.reload_pending);
        let Some(StagedApi::Ready(next)) = self.dispatch_gate.take_staged() else {
            unreachable!("upgrade committed without preparing the API generation");
        };
        for (&idx, host) in &next.durable_actors {
            host.set_descriptor(idx);
        }
        let prev = {
            let mut active = self
                .active_gen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *active, next)
        };
        drop(prev);
        let _queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.job_cv.notify_all();
        self.dispatch_gate.finish_quiesce(false);
    }

    fn snapshot_durable_stores(
        &self,
        prev_specs: &[DurableActorSpec],
        next_specs: &[DurableActorSpec],
    ) -> Result<Vec<(PathBuf, PathBuf, bool)>, String> {
        use rustix::fs::{Mode, OFlags, open};
        let mut paths = std::collections::BTreeSet::new();
        for specs in [prev_specs, next_specs] {
            let pairs: Vec<_> = specs
                .iter()
                .map(|spec| (spec.svc_idx, spec.actor_name.clone()))
                .collect();
            if !pairs.is_empty() {
                paths.extend(
                    resolve_durable_actor_stores(&self.data_dir, &pairs)?
                        .into_iter()
                        .map(|(_, _, path)| path),
                );
            }
        }
        let suffix_path = |p: &Path, suffix: &str| {
            let mut os = p.as_os_str().to_os_string();
            os.push(suffix);
            PathBuf::from(os)
        };
        let mut tracked = Vec::new();
        for db_path in paths {
            for candidate in [
                db_path.clone(),
                suffix_path(&db_path, "-wal"),
                suffix_path(&db_path, "-shm"),
            ] {
                let bak = suffix_path(&candidate, ".reload-bak");
                let saved = (|| -> std::io::Result<bool> {
                    let source = match open(
                        &candidate,
                        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                        Mode::empty(),
                    ) {
                        Ok(source) => source,
                        Err(Errno::NOENT) => return Ok(false),
                        Err(err) => return Err(err.into()),
                    };
                    let mut input = std::fs::File::from(source);
                    if !input.metadata()?.is_file() {
                        return Err(std::io::Error::other(
                            "durable store snapshot requires a regular file",
                        ));
                    }
                    let dest = open(
                        &bak,
                        OFlags::WRONLY
                            | OFlags::CREATE
                            | OFlags::EXCL
                            | OFlags::CLOEXEC
                            | OFlags::NOFOLLOW,
                        Mode::RUSR | Mode::WUSR,
                    )?;
                    let mut dest = std::fs::File::from(dest);
                    let result = std::io::copy(&mut input, &mut dest).and_then(|_| dest.sync_all());
                    if result.is_err() {
                        let _ = std::fs::remove_file(&bak);
                    }
                    result.map(|()| true)
                })();
                match saved {
                    Ok(existed) => tracked.push((candidate, bak, existed)),
                    Err(err) => {
                        Self::discard_store_backups(&tracked);
                        return Err(format!(
                            "could not snapshot durable store {} before reload: {err}",
                            candidate.display()
                        ));
                    }
                }
            }
        }
        Ok(tracked)
    }

    fn discard_store_backups(backups: &[(PathBuf, PathBuf, bool)]) {
        for (_, bak, existed) in backups {
            if *existed {
                let _ = std::fs::remove_file(bak);
            }
        }
    }

    fn restore_store_backups(backups: &[(PathBuf, PathBuf, bool)]) -> std::io::Result<()> {
        for (orig, bak, existed) in backups {
            if *existed {
                std::fs::rename(bak, orig)?;
            } else if let Err(err) = std::fs::remove_file(orig)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(err);
            }
        }
        Ok(())
    }

    fn reload_from_spec(
        &self,
        entry_file: &[u8],
        library: Option<&Path>,
        collect_watch: bool,
    ) -> SpecReloadResult {
        // Phase A: compile artifact completely lock-free while prev keeps serving traffic.
        let next_id = self.gen_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let (artifact, watched) = compile_api_artifact(ApiCompileSpec {
            entry_file: Some(entry_file.to_vec()),
            bundle_bytes: None,
            compile_context: None,
            library: library.map(Path::to_path_buf),
            limits: self.limits,
            gen_id: next_id,
            collect_watch,
        })
        .map_err(|(_, diag, wf)| (diag, wf))?;

        // Phase B: serialize reloads, drain in_flight == 0, quiesce prev actors/stores, adopt or
        // migrate, run `every start`, and swap atomically (rolling back cleanly on any failure).
        let _permit = self.reserve_reload().ok_or_else(|| {
            (
                b"mo serve: another API reload is in progress\n".to_vec(),
                watched.clone(),
            )
        })?;
        let _quiesce_guard = self.dispatch_gate.begin_quiesce_and_wait().map_err(|err| {
            (
                format!("mo serve: reload refused: {err}\n").into_bytes(),
                watched.clone(),
            )
        })?;

        let prev = self.current_gen();
        let exported = prev
            .actors
            .as_ref()
            .map(|rt| rt.export_states())
            .unwrap_or_default();
        let preserved_names: Vec<String> = exported.iter().map(|e| e.name.clone()).collect();
        check_durable_reload(&prev, &artifact.durable_specs, None).map_err(|err| {
            (
                format!("mo serve: reload refused: {err}\n").into_bytes(),
                watched.clone(),
            )
        })?;

        let durable_changed = prev.durable_bundle != artifact.durable_bundle;
        let has_start_jobs = artifact.jobs.iter().any(|job| job.on_start);
        let mut closed_prev_durable = false;
        let mut store_backups = Vec::new();
        let durable_actors = if prev.durable_actors.is_empty()
            || (!durable_changed && !has_start_jobs)
        {
            prev.durable_actors.clone()
        } else {
            let Some(cfg) = self.durable_cfg.get() else {
                return Err((
                    b"mo serve: reload refused: durable actor host config unavailable\n".to_vec(),
                    watched,
                ));
            };
            // Close prev ServiceLoop & ServiceStore handles completely before snapshotting/opening next stores.
            for host in prev.durable_actors.values() {
                host.shutdown();
            }
            closed_prev_durable = true;
            store_backups =
                match self.snapshot_durable_stores(&prev.durable_specs, &artifact.durable_specs) {
                    Ok(b) => b,
                    Err(err) => {
                        self.reopen_prev_durable_best_effort(cfg, &prev, &[]);
                        return Err((
                            format!("mo serve: reload refused: {err}\n").into_bytes(),
                            watched,
                        ));
                    }
                };
            match start_durable_hosts(
                &self.data_dir,
                self.library.as_deref(),
                self.limits,
                cfg,
                &artifact.durable_specs,
                if durable_changed {
                    artifact.durable_bundle.as_ref()
                } else {
                    None
                },
            ) {
                Ok(hosts) => hosts,
                Err(err) => {
                    self.reopen_prev_durable_best_effort(cfg, &prev, &store_backups);
                    return Err((
                        format!("mo serve: reload refused: {err}\n").into_bytes(),
                        watched,
                    ));
                }
            }
        };

        let next_actors = if artifact.ephemeral_services.is_empty() {
            None
        } else {
            match SharedActorRuntime::start_with_states(
                Arc::clone(&artifact.wire),
                self.limits,
                artifact.ephemeral_services.clone(),
                exported,
            ) {
                Ok(rt) => Some(rt),
                Err(err) => {
                    if closed_prev_durable {
                        for host in durable_actors.values() {
                            host.shutdown();
                        }
                        if let Some(cfg) = self.durable_cfg.get() {
                            self.reopen_prev_durable_best_effort(cfg, &prev, &store_backups);
                        }
                    }
                    return Err((
                        format!("mo serve: reload refused: {err}\n").into_bytes(),
                        watched,
                    ));
                }
            }
        };

        let next_gen = ApiGeneration::from_artifact(artifact, next_actors, durable_actors);
        if let Err(reason) = run_start_jobs(self, &next_gen) {
            if closed_prev_durable {
                for host in next_gen.durable_actors.values() {
                    host.shutdown();
                }
                if let Some(cfg) = self.durable_cfg.get() {
                    self.reopen_prev_durable_best_effort(cfg, &prev, &store_backups);
                }
            }
            return Err((
                format!("mo serve: reload refused: {reason}\n").into_bytes(),
                watched,
            ));
        }

        Self::discard_store_backups(&store_backups);
        let mut actual_preserved: Vec<String> = next_gen
            .actors
            .as_ref()
            .map(|rt| {
                rt.inspect_actors()
                    .into_iter()
                    .filter(|a| preserved_names.contains(&a.name))
                    .map(|a| a.name)
                    .collect()
            })
            .unwrap_or_default();
        for host in next_gen.durable_actors.values() {
            actual_preserved.push(host.actor_name().to_string());
        }
        for (&idx, host) in &next_gen.durable_actors {
            host.set_descriptor(idx);
        }

        let old_gen = {
            let mut ag = self
                .active_gen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::replace(&mut *ag, Arc::new(next_gen))
        };
        drop(old_gen);
        let _queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.job_cv.notify_all();
        Ok((next_id, actual_preserved, watched))
    }

    fn reopen_prev_durable_best_effort(
        &self,
        cfg: &DurableHostSettings,
        prev: &ApiGeneration,
        store_backups: &[(PathBuf, PathBuf, bool)],
    ) {
        if let Err(err) = Self::restore_store_backups(store_backups) {
            eprintln!("mo serve: durable store rollback failed: {err}");
            self.stopping.store(true, Ordering::Release);
            wake_poller(&self.wake_write);
            return;
        }
        if prev.durable_specs.is_empty() {
            return;
        }
        match start_durable_hosts(
            &self.data_dir,
            self.library.as_deref(),
            self.limits,
            cfg,
            &prev.durable_specs,
            None,
        ) {
            Ok(reopened) => {
                let mut ag = self
                    .active_gen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut cloned = (**ag).clone();
                cloned.durable_actors = reopened;
                *ag = Arc::new(cloned);
            }
            Err(err) => {
                eprintln!("mo serve: rollback durable restore failed: {err}");
                self.stopping.store(true, Ordering::Release);
                wake_poller(&self.wake_write);
            }
        }
    }

    pub(crate) fn hot_reload(
        &self,
        entry_file: &[u8],
        library: Option<&Path>,
    ) -> Result<(u64, Vec<String>), String> {
        self.reload_from_spec(entry_file, library, false)
            .map(|(id, preserved, _)| (id, preserved))
            .map_err(|(diag, _)| String::from_utf8_lossy(&diag).trim().to_string())
    }
}

#[cfg(unix)]
fn check_durable_reload(
    previous: &ApiGeneration,
    next: &[DurableActorSpec],
    upgraded_actor: Option<&str>,
) -> Result<(), String> {
    if previous.durable_specs.len() != next.len() {
        return Err(
            "durable actor bindings changed; restart the API to change its actor layout".into(),
        );
    }
    for after in next {
        let Some(before) = previous.durable_specs.iter().find(|before| {
            before.actor_name == after.actor_name && before.module_name == after.module_name
        }) else {
            return Err(
                "durable actor bindings changed; restart the API to change its actor layout".into(),
            );
        };
        let name = format!("{}.{}", after.module_name, after.actor_name);
        if !previous.durable_actors.contains_key(&before.svc_idx) {
            return Err(format!("durable actor `{name}` has no running host"));
        }
        if upgraded_actor != Some(name.as_str()) && before.call_abi != after.call_abi {
            return Err(format!(
                "the call interface of durable actor `{name}` changed; upgrade that actor explicitly"
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
enum DispatchOutcome {
    Completed {
        status: i32,
        keep_alive: bool,
    },
    UpgradedSse {
        status: i32,
    },
    UpgradedWebSocket {
        status: i32,
    },
    Unsent {
        status: i32,
        content_type: Option<String>,
        body: Vec<u8>,
    },
}

#[cfg(unix)]
fn send_error_status_opt(stream_opt: &mut Option<ClientStream>, code: i64, err_code: &str) {
    if let Some(stream) = stream_opt.as_mut() {
        let _ = send_json_status(stream, code, err_code, None, false, false);
    }
}

struct WorkerCache {
    gen_id: u64,
    image: Image,
    #[cfg(unix)]
    sqlite_pool: SqlitePool,
}

fn ensure_worker_cache<'a>(
    cache: &'a mut Option<WorkerCache>,
    generation: &ApiGeneration,
    limits: Limits,
) -> Option<&'a WorkerCache> {
    let need_load = cache.as_ref().is_none_or(|c| c.gen_id != generation.id);
    if need_load {
        if let Some(prev) = cache.take() {
            #[cfg(unix)]
            prev.sqlite_pool.clear();
        }
        let file = decode_file(&generation.wire).ok()?;
        let image = Image::init(file, limits).ok()?;
        *cache = Some(WorkerCache {
            gen_id: generation.id,
            image,
            #[cfg(unix)]
            sqlite_pool: SqlitePool::new(),
        });
    }
    cache.as_ref()
}

fn append_capability_and_actor_args(
    proc: &mut Process<'_>,
    generation: &ApiGeneration,
    image: &Image,
    fn_idx: u32,
    param_start: usize,
    args: &mut Vec<mo_heap::Value>,
) -> bool {
    let params = &image.file().functions[fn_idx as usize].parameters;
    let actor_base = params.len().saturating_sub(generation.actor_services.len());
    for (i, p) in params.iter().enumerate().skip(param_start) {
        let cap_kind = image.file().types.get(p.ty).capability;
        if cap_kind == Some(Capability::Simulation) {
            let Some(&svc_idx) = generation.actor_services.get(i.saturating_sub(actor_base)) else {
                return false;
            };
            #[cfg(unix)]
            if let Some(host) = generation.durable_actors.get(&svc_idx) {
                let backend: Arc<dyn mo_vm::ActorBackend> = Arc::clone(host) as _;
                let Ok(v) = proc.make_external_actor(p.ty, svc_idx, backend) else {
                    return false;
                };
                args.push(v);
                continue;
            }
            let Some(ref actors) = generation.actors else {
                return false;
            };
            let Ok(v) = proc.make_shared_live_actor(p.ty, svc_idx, Arc::clone(actors)) else {
                return false;
            };
            args.push(v);
        } else {
            let Ok(v) = proc.make_real_capability(p.ty) else {
                return false;
            };
            args.push(v);
        }
    }
    true
}

#[cfg(unix)]
fn trace_frames_for(
    file: &mo_bytecode::BytecodeFile,
    frames: &[mo_vm::DefectFrame],
) -> Vec<mo_host::trace::TraceFrame> {
    frames
        .iter()
        .map(|f| {
            let (file_name, start, end) = match f.span {
                Some((file_idx, start, end)) => (
                    String::from_utf8_lossy(&file.files[file_idx as usize]).into_owned(),
                    start,
                    end,
                ),
                None => (String::new(), 0, 0),
            };
            mo_host::trace::TraceFrame {
                function: file.function_name(f.function).to_string(),
                file: file_name,
                start,
                end,
            }
        })
        .collect()
}

#[cfg(unix)]
struct ApiTraceMeta<'a> {
    status: u16,
    method: &'a str,
    path: &'a str,
    reason: String,
}

#[cfg(unix)]
fn finish_api_trace(
    pool: &WorkerPool,
    recorder: &mo_host::trace::TraceRecorder,
    bundle: &[u8],
    outcome: mo_host::trace::TraceOutcome,
    total_steps: u64,
    meta: ApiTraceMeta<'_>,
) {
    let ApiTraceMeta {
        status,
        method,
        path,
        reason,
    } = meta;
    use mo_host::trace::encode_trace;
    let mut trace = recorder.finish(outcome, total_steps);
    trace.source_bundle = bundle.to_vec();
    let Ok(bytes) = encode_trace(&trace) else {
        return;
    };
    let id = pool.trace_counter.fetch_add(1, Ordering::Relaxed) + 1;
    let timestamp_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    if let Some(dir) = &pool.record_dir {
        let final_path = dir.join(format!("req-{id}-{status}.motrace"));
        let _ = mo_host::trace_file::write_recording(&final_path, &bytes);
    }
    let entry = RecentTraceEntry {
        id,
        timestamp_us,
        method: method.to_string(),
        path: path.to_string(),
        status,
        reason,
        trace_bytes: bytes,
    };
    let mut ring = pool
        .recent_traces
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ring.push_back(entry);
    while ring.len() > mo_def::limits::MO_LIMIT_API_RECENT_TRACES as usize {
        ring.pop_front();
    }
}

#[cfg(unix)]
fn mcp_admitted(headers: &[(String, String)], authorities: &[String], cors: Option<&str>) -> bool {
    let mut hosts = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"));
    let Some((_, host)) = hosts.next() else {
        return false;
    };
    if hosts.next().is_some() || !authorities.iter().any(|a| a.eq_ignore_ascii_case(host)) {
        return false;
    }
    let mut origins = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("origin"));
    let Some((_, origin)) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    matches!(scheme, "http" | "https")
        && !authority.is_empty()
        && !authority
            .bytes()
            .any(|b| matches!(b, b'/' | b'?' | b'#' | b'@' | b',' | b' ' | b'\t'))
        && (authority.eq_ignore_ascii_case(host)
            || cors.is_some_and(|allowed| allowed.eq_ignore_ascii_case(origin)))
}

#[cfg(unix)]
struct WsUpgradeSpec {
    topics: Vec<String>,
    to: String,
    on_connect: Option<String>,
    on_close: Option<String>,
}

#[cfg(unix)]
#[derive(Default)]
struct DecodedEffects {
    subscribe: Option<SseSubscribeSpec>,
    publishes: Vec<SsePublishSpec>,
    relay: Option<SseRelaySpec>,
    ws_upgrade: Option<WsUpgradeSpec>,
    jobs: Vec<QueuedJob>,
}

#[cfg(unix)]
fn extract_struct_field(
    heap: &mo_heap::Heap,
    types: &TypeTable,
    ty: u32,
    val: &mo_heap::Value,
    field_idx: u32,
) -> mo_heap::Value {
    match types.get(ty).kind {
        TypeKind::Choice => heap.extract_case_field(types, ty, val, 0, field_idx),
        _ => heap.extract_field(val, field_idx),
    }
}

#[cfg(unix)]
fn struct_field_ty(types: &TypeTable, ty: u32, field_idx: usize) -> Option<u32> {
    let td = types.get(ty);
    match td.kind {
        TypeKind::Choice => td.cases.first()?.fields.get(field_idx).map(|f| f.ty),
        _ => td.fields.get(field_idx).map(|f| f.ty),
    }
}

#[cfg(unix)]
fn extract_option_text(
    heap: &mo_heap::Heap,
    types: &TypeTable,
    opt_ty: u32,
    val: &mo_heap::Value,
) -> Option<String> {
    let tag = val.as_tag();
    let td = types.get(opt_ty);
    if td.cases.get(tag as usize).is_some_and(|c| c.name == "Some") {
        Some(
            heap.extract_case_field(types, opt_ty, val, tag, 0)
                .as_text()
                .to_string(),
        )
    } else {
        None
    }
}

#[cfg(unix)]
fn decode_response_effects(
    file: &mo_bytecode::BytecodeFile,
    heap: &mo_heap::Heap,
    host: &HostContext,
    result_ty: u32,
    result: &mo_heap::Value,
    generation: &ApiGeneration,
) -> DecodedEffects {
    let mut out = DecodedEffects::default();
    let types = &file.types;
    let Some(&eff_list_ty) = types.get(result_ty).parameters.get(3) else {
        return out;
    };
    let Some(&eff_ty) = types.get(eff_list_ty).parameters.first() else {
        return out;
    };
    let eff_td = types.get(eff_ty);
    let eff_val_list = heap.extract_field(result, 3);
    let mut job_bytes = 0;
    for eff_val in eff_val_list.as_list() {
        let tag = eff_val.as_tag();
        let Some(case) = eff_td.cases.get(tag as usize) else {
            continue;
        };
        match case.name.as_str() {
            "SseSubscribe" => {
                let topics_val = heap.extract_case_field(types, eff_ty, eff_val, tag, 0);
                let topics =
                    normalize_topics(topics_val.as_list().iter().map(mo_heap::Value::as_text));
                let last_id = case.fields.get(1).and_then(|f| {
                    let v = heap.extract_case_field(types, eff_ty, eff_val, tag, 1);
                    extract_option_text(heap, types, f.ty, &v)
                });
                if let Some(spec) = validate_subscribe_spec(topics, last_id) {
                    out.subscribe = Some(spec);
                }
            }
            "SsePublishEffect" => {
                if out.publishes.len() >= MO_LIMIT_API_SSE_PUBLISH_PER_RESPONSE as usize {
                    continue;
                }
                let topic = heap
                    .extract_case_field(types, eff_ty, eff_val, tag, 0)
                    .as_text()
                    .to_string();
                let event = case.fields.get(1).and_then(|f| {
                    let v = heap.extract_case_field(types, eff_ty, eff_val, tag, 1);
                    extract_option_text(heap, types, f.ty, &v)
                });
                let data = heap
                    .extract_case_field(types, eff_ty, eff_val, tag, 2)
                    .as_text()
                    .to_string();
                if let Some(ev) = validate_publish_spec(topic, event, data) {
                    out.publishes.push(ev);
                }
            }
            "SseRelayEffect" => {
                let Some(relay_ty) = case.fields.first().map(|f| f.ty) else {
                    continue;
                };
                let relay_val = heap.extract_case_field(types, eff_ty, eff_val, tag, 0);
                let method = extract_struct_field(heap, types, relay_ty, &relay_val, 0)
                    .as_text()
                    .to_string();
                let url = extract_struct_field(heap, types, relay_ty, &relay_val, 1)
                    .as_text()
                    .to_string();
                let hdrs_val = extract_struct_field(heap, types, relay_ty, &relay_val, 2);
                let list = hdrs_val.as_list();
                if list.len() > MO_LIMIT_API_SSE_RELAY_HEADERS as usize {
                    continue;
                }
                let mut headers = Vec::with_capacity(list.len());
                let mut remaining = MO_LIMIT_API_SSE_RELAY_HEADER_BYTES as usize;
                for pair in list {
                    let name = heap.extract_field(pair, 0);
                    let value = heap.extract_field(pair, 1);
                    let (name, value) = (name.as_text(), value.as_text());
                    let size = name.len().saturating_add(value.len());
                    if size > remaining {
                        break;
                    }
                    remaining -= size;
                    headers.push((name.to_string(), value.to_string()));
                }
                if headers.len() != list.len() {
                    continue;
                }
                let body_val = extract_struct_field(heap, types, relay_ty, &relay_val, 3);
                let body = body_val.as_text();
                if body.len() > MO_LIMIT_API_SSE_RELAY_BODY_BYTES as usize {
                    continue;
                }
                let mode = extract_struct_field(heap, types, relay_ty, &relay_val, 4)
                    .as_text()
                    .to_string();
                let idle_timeout_ms =
                    extract_struct_field(heap, types, relay_ty, &relay_val, 5).as_int();
                let opt_field = |idx: usize| -> Option<String> {
                    let fty = struct_field_ty(types, relay_ty, idx)?;
                    let v = extract_struct_field(heap, types, relay_ty, &relay_val, idx as u32);
                    extract_option_text(heap, types, fty, &v)
                };
                let token_event = opt_field(6);
                let done_event = opt_field(7);
                let done_data = opt_field(8);
                let error_event = opt_field(9);
                let raw = RawSseRelayInput {
                    method,
                    url,
                    headers,
                    body: body.to_string(),
                    mode,
                    idle_timeout_ms,
                    token_event,
                    done_event,
                    done_data,
                    error_event,
                };
                if host.is_sse_relay_authorized(&raw.authorization_directive())
                    && let Some(spec) = validate_relay_spec(raw)
                {
                    out.relay = Some(spec);
                }
            }
            "WebSocketUpgrade" => {
                let topics_val = heap.extract_case_field(types, eff_ty, eff_val, tag, 0);
                let topics =
                    normalize_topics(topics_val.as_list().iter().map(mo_heap::Value::as_text));
                let to = heap
                    .extract_case_field(types, eff_ty, eff_val, tag, 1)
                    .as_text()
                    .to_string();
                let on_connect = case.fields.get(2).and_then(|f| {
                    let v = heap.extract_case_field(types, eff_ty, eff_val, tag, 2);
                    extract_option_text(heap, types, f.ty, &v)
                });
                let on_close = case.fields.get(3).and_then(|f| {
                    let v = heap.extract_case_field(types, eff_ty, eff_val, tag, 3);
                    extract_option_text(heap, types, f.ty, &v)
                });
                out.ws_upgrade = Some(WsUpgradeSpec {
                    topics,
                    to,
                    on_connect,
                    on_close,
                });
            }
            "SpawnJob" => {
                if out.jobs.len() >= MO_LIMIT_API_JOB_QUEUE as usize {
                    continue;
                }
                let name_val = heap.extract_case_field(types, eff_ty, eff_val, tag, 0);
                let name = name_val.as_text();
                if !generation
                    .jobs
                    .iter()
                    .any(|job| job.name == name && !job.has_schedule && !job.on_start)
                {
                    continue;
                }
                let payload_val = heap.extract_case_field(types, eff_ty, eff_val, tag, 1);
                let payload = payload_val.as_bytes();
                if payload.len() > MO_LIMIT_API_JOB_PAYLOAD_BYTES as usize
                    || job_bytes + payload.len() > MO_LIMIT_API_JOB_RESPONSE_BYTES as usize
                {
                    continue;
                }
                job_bytes += payload.len();
                out.jobs.push(QueuedJob {
                    generation: generation.id,
                    name: name.to_string(),
                    payload: payload.to_vec(),
                });
            }
            _ => {}
        }
    }
    out
}

#[cfg(unix)]
struct VmWireOutput {
    status_code: i64,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    effects: DecodedEffects,
}

#[cfg(unix)]
fn run_vm_wire_dispatch(
    pool: &WorkerPool,
    cache: &mut Option<WorkerCache>,
    req: &ParsedHttpRequest,
    req_path: &str,
    websocket_accept: Option<&str>,
    stream_opt: &mut Option<ClientStream>,
) -> Result<(Arc<ApiGeneration>, VmWireOutput), DispatchOutcome> {
    let generation = pool.current_gen();

    let is_mcp_route = generation.mcp_paths.iter().any(|p| p == req_path);
    if is_mcp_route {
        if !mcp_admitted(
            &req.headers,
            &pool.mcp_authorities,
            generation.cors.as_deref(),
        ) {
            send_error_status_opt(stream_opt, 403, "forbidden_authority");
            return Err(DispatchOutcome::Completed {
                status: 403,
                keep_alive: false,
            });
        }
        if req.body.len() > MCP_MAX_BODY_BYTES {
            send_error_status_opt(stream_opt, 413, "payload_too_large");
            return Err(DispatchOutcome::Completed {
                status: 413,
                keep_alive: false,
            });
        }
        if matches!(req.method.as_str(), "POST" | "DELETE")
            && let Some((_, sid)) = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id"))
            && !pool.has_mcp_session(req_path, sid.trim())
        {
            send_error_status_opt(stream_opt, 404, "session_not_found");
            return Err(DispatchOutcome::Completed {
                status: 404,
                keep_alive: false,
            });
        }
    }

    if websocket_accept.is_some()
        && !crate::websocket::origin_allowed(&req.headers, generation.cors.as_deref())
    {
        send_error_status_opt(stream_opt, 403, "forbidden_origin");
        return Err(DispatchOutcome::Completed {
            status: 403,
            keep_alive: false,
        });
    }

    let Some(worker) = ensure_worker_cache(cache, &generation, pool.limits) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return Err(DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        });
    };

    let image = &worker.image;
    let env_vars = worker_env_vars(pool);
    let mut host = match HostContext::stdio_with_root(Vec::new(), env_vars, Some(&pool.data_dir)) {
        Ok(h) => h,
        Err(_) => {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return Err(DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            });
        }
    };
    host.set_sqlite_pool(worker.sqlite_pool.clone());
    host.enable_parallel_tasks();
    let recorder = mo_host::trace::TraceRecorder::new(
        mo_host::trace::TraceKind::ApiRequest,
        generation.entry_source.clone(),
        generation.program_sha256,
        generation.wire_fn,
        Vec::new(),
        Vec::new(),
        Some(mo_host::trace::RecordedHttpRequest {
            method: req.method.clone(),
            target: req.target.clone(),
            headers: req.headers.clone(),
            body: req.body.clone(),
        }),
    );
    host.set_trace_recorder(recorder.clone());
    let mut proc = Process::new(image, pool.limits, host);
    let fn_def = &image.file().functions[generation.wire_fn as usize];
    let pcount = fn_def.parameters.len();

    let mut args = Vec::with_capacity(pcount);
    let Ok(m_val) = proc.heap().alloc_text(req.method.clone()) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return Err(DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        });
    };
    args.push(m_val);
    let Ok(t_val) = proc.heap().alloc_text(req.target.clone()) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return Err(DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        });
    };
    args.push(t_val);

    let list_ty = fn_def.parameters[2].ty;
    let pair_ty = image.file().types.get(list_ty).parameters[0];
    let Some(pair_layout) = image.file().types.find_tuple_layout(pair_ty) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return Err(DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        });
    };
    let mut hdr_items = VecDeque::with_capacity(req.headers.len());
    for (k, v) in &req.headers {
        let Ok(kv) = proc.heap().alloc_text(k.clone()) else {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return Err(DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            });
        };
        let Ok(vv) = proc.heap().alloc_text(v.clone()) else {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return Err(DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            });
        };
        let Ok(pair) = proc
            .heap()
            .construct(&image.file().types, pair_layout, vec![kv, vv])
        else {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return Err(DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            });
        };
        hdr_items.push_back(pair);
    }
    let Ok(hdr_list) = proc.heap().alloc_list(hdr_items) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return Err(DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        });
    };
    args.push(hdr_list);

    let Ok(body_val) = proc.heap().alloc_bytes(req.body.clone()) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return Err(DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        });
    };
    args.push(body_val);

    if !append_capability_and_actor_args(
        &mut proc,
        &generation,
        image,
        generation.wire_fn,
        4,
        &mut args,
    ) {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return Err(DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        });
    }

    let (outcome, steps_used) = crate::call_with_budget_isolated(
        &mut proc,
        generation.wire_fn,
        args,
        MO_LIMIT_API_REQUEST_WORK,
    );
    let outcome_is_failed = matches!(&outcome, Outcome::Failed(_));
    let result = match outcome {
        Outcome::Returned(v) => v,
        Outcome::Failed(d) | Outcome::Stopped(d) => {
            let trace_outcome = if outcome_is_failed {
                mo_host::trace::TraceOutcome::Failed {
                    reason: d.reason.clone(),
                    detail: d.detail.clone(),
                    frames: trace_frames_for(image.file(), &d.frames),
                }
            } else {
                mo_host::trace::TraceOutcome::Stopped {
                    reason: d.reason.clone(),
                    detail: d.detail.clone(),
                    frames: trace_frames_for(image.file(), &d.frames),
                }
            };
            finish_api_trace(
                pool,
                &recorder,
                &generation.trace_bundle,
                trace_outcome,
                steps_used,
                ApiTraceMeta {
                    status: 500,
                    method: &req.method,
                    path: req_path,
                    reason: d.reason.clone(),
                },
            );
            let _guard = pool
                .log_mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            eprintln!(
                "mo serve: failure: {} {}\nbug: {}",
                req.method, req_path, d.reason
            );
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return Err(DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            });
        }
    };

    let mut status_code = proc.heap().extract_field(&result, 0).as_int();
    if !(100..=599).contains(&status_code) {
        status_code = 500;
    }
    let res_headers_val = proc.heap().extract_field(&result, 1);
    let headers: Vec<(String, String)> = res_headers_val
        .as_list()
        .iter()
        .map(|pair| {
            (
                proc.heap().extract_field(pair, 0).as_text().to_string(),
                proc.heap().extract_field(pair, 1).as_text().to_string(),
            )
        })
        .collect();
    let body = proc.heap().extract_field(&result, 2).as_bytes().to_vec();
    let effects = decode_response_effects(
        image.file(),
        proc.heap(),
        proc.host(),
        fn_def.result_type,
        &result,
        &generation,
    );
    if status_code >= 500 {
        finish_api_trace(
            pool,
            &recorder,
            &generation.trace_bundle,
            mo_host::trace::TraceOutcome::HttpResponse {
                status: status_code as u16,
                reason: None,
            },
            steps_used,
            ApiTraceMeta {
                status: status_code as u16,
                method: &req.method,
                path: req_path,
                reason: format!("http {status_code}"),
            },
        );
    }

    Ok((
        generation,
        VmWireOutput {
            status_code,
            headers,
            body,
            effects,
        },
    ))
}

#[cfg(unix)]
fn dispatch_vm_request(
    pool: &WorkerPool,
    cache: &mut Option<WorkerCache>,
    req: &ParsedHttpRequest,
    req_path: &str,
    keep_alive: bool,
    trailing_buf: &mut Vec<u8>,
    stream_opt: &mut Option<ClientStream>,
) -> DispatchOutcome {
    let dispatch = pool.enter_dispatch();
    let websocket_accept = crate::websocket::accept_key(&req.method, &req.headers);
    let (generation, vm_out) = match run_vm_wire_dispatch(
        pool,
        cache,
        req,
        req_path,
        websocket_accept.as_deref(),
        stream_opt,
    ) {
        Ok(ok) => ok,
        Err(early) => return early,
    };

    let VmWireOutput {
        status_code,
        headers: res_headers,
        body: res_body,
        mut effects,
    } = vm_out;
    let is_mcp_route = generation.mcp_paths.iter().any(|p| p == req_path);

    let is_head = req.method.eq_ignore_ascii_case("HEAD");
    let no_body = (100..200).contains(&status_code) || status_code == 204 || status_code == 304;
    let effective_ka = keep_alive && status_code < 500;

    let mut mcp_session_action: Option<String> = None;
    let mut mcp_session_close_id: Option<String> = None;
    let mut content_type_val: Option<String> = None;
    let mut has_cache_control = false;
    let mut has_accel_buffering = false;

    let mut head = format!(
        "HTTP/1.1 {status_code} {}\r\n",
        status_reason_phrase(status_code)
    );
    for (name, val) in &res_headers {
        if name.eq_ignore_ascii_case(MCP_OPEN_SESSION_HEADER) {
            mcp_session_action = Some(val.trim().to_string());
            continue;
        }
        if name.eq_ignore_ascii_case(MCP_SESSION_ID_HEADER) {
            mcp_session_close_id = Some(val.trim().to_string());
            continue;
        }
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        if name.eq_ignore_ascii_case("content-type") {
            content_type_val = Some(val.clone());
        } else if name.eq_ignore_ascii_case("cache-control") {
            has_cache_control = true;
        } else if name.eq_ignore_ascii_case("x-accel-buffering") {
            has_accel_buffering = true;
        }
        let sn = sanitize_header(name.as_bytes(), true);
        if sn.is_empty() {
            continue;
        }
        let sv = sanitize_header(val.as_bytes(), false);
        head.push_str(&sn);
        head.push_str(": ");
        head.push_str(&sv);
        head.push_str("\r\n");
    }

    if is_mcp_route && let Some(ref action) = mcp_session_action {
        if action == "open" {
            let Some(sid) = pool.open_mcp_session(req_path) else {
                send_error_status_opt(stream_opt, 503, "session_unavailable");
                return DispatchOutcome::Completed {
                    status: 503,
                    keep_alive: false,
                };
            };
            head.push_str("Mcp-Session-Id: ");
            head.push_str(&sid);
            head.push_str("\r\n");
        } else if action == "close"
            && let Some(ref sid) = mcp_session_close_id
        {
            pool.close_mcp_session(req_path, sid);
        }
    }

    if status_code == 101
        && let Some(ws) = effects.ws_upgrade.take()
    {
        let Some(stream) = stream_opt.take() else {
            return DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            };
        };
        let mut connect_hook = None;
        let outcome = upgrade_websocket(
            pool,
            req,
            stream,
            head,
            ws,
            websocket_accept,
            trailing_buf,
            &mut connect_hook,
        );
        if matches!(outcome, DispatchOutcome::UpgradedWebSocket { .. }) {
            if !effects.publishes.is_empty() {
                pool.sse_broker.publish(&effects.publishes);
                pool.ws_hub.publish(&effects.publishes);
            }
            if !effects.jobs.is_empty() {
                pool.enqueue_spawned_jobs(effects.jobs);
            }
            drop(dispatch);
            if let Some(hook) = connect_hook {
                run_ws_connect_hook(pool, cache, hook.ws_id, &hook.path, &hook.base_headers);
            }
        }
        return outcome;
    }

    if status_code == 200
        && !is_head
        && let Some(sub_spec) = effects.subscribe.take()
    {
        if content_type_val.is_none() {
            head.push_str("Content-Type: text/event-stream; charset=utf-8\r\n");
        }
        if !has_cache_control {
            head.push_str("Cache-Control: no-cache, no-transform\r\n");
        }
        if !has_accel_buffering {
            head.push_str("X-Accel-Buffering: no\r\n");
        }
        head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
        let mut initial_wire = head.into_bytes();
        if !res_body.is_empty() {
            initial_wire.extend_from_slice(&encode_http_chunk(&res_body));
        }
        if let Some(stream) = stream_opt.take() {
            match pool.sse_broker.register_client(
                stream,
                initial_wire,
                sub_spec,
                pool.stream_commit(effects.jobs),
            ) {
                Ok(()) => {
                    if !effects.publishes.is_empty() {
                        pool.sse_broker.publish(&effects.publishes);
                        pool.ws_hub.publish(&effects.publishes);
                    }
                    return DispatchOutcome::UpgradedSse { status: 200 };
                }
                Err(mut returned) => {
                    let _ = send_json_status(
                        &mut returned,
                        503,
                        "service_unavailable",
                        generation.cors.as_deref(),
                        false,
                        false,
                    );
                    return DispatchOutcome::Completed {
                        status: 503,
                        keep_alive: false,
                    };
                }
            }
        }
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    }

    if status_code == 200
        && !is_head
        && let Some(r_spec) = effects.relay.take()
    {
        if content_type_val.is_none() {
            head.push_str("Content-Type: text/event-stream; charset=utf-8\r\n");
        }
        if !has_cache_control {
            head.push_str("Cache-Control: no-cache, no-transform\r\n");
        }
        if !has_accel_buffering {
            head.push_str("X-Accel-Buffering: no\r\n");
        }
        head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
        let mut initial_wire = head.into_bytes();
        if !res_body.is_empty() {
            initial_wire.extend_from_slice(&encode_http_chunk(&res_body));
        }
        if let Some(stream) = stream_opt.take() {
            match pool.sse_relay.spawn(
                stream,
                initial_wire,
                r_spec,
                pool.stream_commit(effects.jobs),
            ) {
                Ok(()) => {
                    if !effects.publishes.is_empty() {
                        pool.sse_broker.publish(&effects.publishes);
                        pool.ws_hub.publish(&effects.publishes);
                    }
                    return DispatchOutcome::UpgradedSse { status: 200 };
                }
                Err(Some(mut returned)) => {
                    let _ = send_json_status(
                        &mut returned,
                        503,
                        "service_unavailable",
                        generation.cors.as_deref(),
                        false,
                        false,
                    );
                    return DispatchOutcome::Completed {
                        status: 503,
                        keep_alive: false,
                    };
                }
                Err(None) => {
                    return DispatchOutcome::Completed {
                        status: 503,
                        keep_alive: false,
                    };
                }
            }
        }
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    }

    let conn_val = if effective_ka { "keep-alive" } else { "close" };
    if no_body {
        head.push_str(&format!("Connection: {conn_val}\r\n\r\n"));
    } else {
        head.push_str(&format!(
            "Content-Length: {}\r\nConnection: {conn_val}\r\n\r\n",
            res_body.len()
        ));
    }

    let Some(stream) = stream_opt.as_mut() else {
        if status_allows_sse_publish(status_code) && !effects.publishes.is_empty() {
            pool.sse_broker.publish(&effects.publishes);
            pool.ws_hub.publish(&effects.publishes);
        }
        if (200..400).contains(&status_code) && !effects.jobs.is_empty() {
            pool.enqueue_spawned_jobs(effects.jobs);
        }
        return DispatchOutcome::Unsent {
            status: status_code as i32,
            content_type: content_type_val,
            body: res_body,
        };
    };
    let mut sent = stream.write_all(head.as_bytes()).is_ok();
    if sent && !no_body && !is_head && !res_body.is_empty() {
        sent = stream.write_all(&res_body).is_ok();
    }
    if sent {
        sent = stream.flush().is_ok();
    }
    if status_allows_sse_publish(status_code) && !effects.publishes.is_empty() {
        pool.sse_broker.publish(&effects.publishes);
        pool.ws_hub.publish(&effects.publishes);
    }
    if sent && (200..400).contains(&status_code) && !effects.jobs.is_empty() {
        pool.enqueue_spawned_jobs(effects.jobs);
    }
    DispatchOutcome::Completed {
        status: status_code as i32,
        keep_alive: sent && effective_ka,
    }
}

#[cfg(unix)]
struct WsConnectHook {
    ws_id: u64,
    path: String,
    base_headers: Vec<(String, String)>,
}

#[cfg(unix)]
#[expect(
    clippy::too_many_arguments,
    reason = "validates and activates an upgraded WebSocket stream in ws_hub"
)]
fn upgrade_websocket(
    pool: &WorkerPool,
    req: &ParsedHttpRequest,
    mut stream: ClientStream,
    head: String,
    ws: WsUpgradeSpec,
    accept: Option<String>,
    trailing_buf: &mut Vec<u8>,
    connect_hook_out: &mut Option<WsConnectHook>,
) -> DispatchOutcome {
    let refuse = |stream: &mut ClientStream, status: i32, wire: &[u8]| {
        let _ = stream.write_all(wire);
        let _ = stream.flush();
        DispatchOutcome::Completed {
            status,
            keep_alive: false,
        }
    };
    if !crate::websocket::valid_route_target(&ws.to)
        || ws
            .on_connect
            .as_deref()
            .is_some_and(|p| !crate::websocket::valid_route_target(p))
        || ws
            .on_close
            .as_deref()
            .is_some_and(|p| !crate::websocket::valid_route_target(p))
    {
        return refuse(
            &mut stream,
            500,
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
    let Some(accept) = accept else {
        return refuse(
            &mut stream,
            426,
            b"HTTP/1.1 426 Upgrade Required\r\nUpgrade: websocket\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    let Some(reservation) = pool.ws_hub.try_reserve() else {
        return refuse(
            &mut stream,
            503,
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    let handshake = format!(
        "{head}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(handshake.as_bytes()).is_err() || stream.flush().is_err() {
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    }
    let base_hdrs = crate::websocket::base_headers(&req.headers);
    let initial_trailing = std::mem::take(trailing_buf);
    let has_on_connect = ws.on_connect.is_some();
    let ws_id = pool.ws_hub.activate(
        reservation,
        stream,
        ws.topics,
        ws.to,
        base_hdrs.clone(),
        has_on_connect,
        ws.on_close,
        initial_trailing,
    );
    if let (Some(ws_id), Some(connect_path)) = (ws_id, ws.on_connect) {
        *connect_hook_out = Some(WsConnectHook {
            ws_id,
            path: connect_path,
            base_headers: base_hdrs,
        });
    }
    DispatchOutcome::UpgradedWebSocket { status: 101 }
}

#[cfg(unix)]
fn park(pool: &WorkerPool, conn: HttpConn) {
    let _ = conn.stream.set_nonblocking(true);
    pool.keepalive_inbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(conn);
    wake_poller(&pool.wake_write);
}

#[cfg(unix)]
fn log_request(pool: &WorkerPool, method: &str, path: &str, status: i32, elapsed: Duration) {
    if !path.starts_with("/__mo") {
        let mut telem = pool
            .telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        telem.record(method, path, status, elapsed.as_micros() as u64);
    }
    let _guard = pool
        .log_mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    eprintln!(
        "mo serve: request: {} {} {} {} {:.2}ms",
        format_utc_now(),
        method,
        path,
        status,
        elapsed.as_secs_f64() * 1000.0
    );
}

#[cfg(unix)]
fn run_ws_connect_hook(
    pool: &WorkerPool,
    cache: &mut Option<WorkerCache>,
    ws_id: u64,
    connect_path: &str,
    base_headers: &[(String, String)],
) {
    let start = Instant::now();
    let req = ParsedHttpRequest {
        method: "POST".to_string(),
        target: connect_path.to_string(),
        http_1_1: true,
        headers: base_headers.to_vec(),
        body: Vec::new(),
    };
    let path = req.target.split('?').next().unwrap_or(&req.target);
    let mut dummy_buf = Vec::new();
    let outcome = dispatch_vm_request(pool, cache, &req, path, false, &mut dummy_buf, &mut None);
    let (status, content_type, body) = match outcome {
        DispatchOutcome::Unsent {
            status,
            content_type,
            body,
        } => (status, content_type, body),
        _ => (500, None, Vec::new()),
    };
    log_request(pool, "WS", path, status, start.elapsed());
    let next_task = if status >= 500 {
        pool.ws_hub.finish_dispatch(ws_id, None, Some(1011))
    } else {
        match encode_reply_frame(content_type.as_deref(), &body) {
            Ok(frame_opt) => pool.ws_hub.finish_dispatch(ws_id, frame_opt, None),
            Err(code) => pool.ws_hub.finish_dispatch(ws_id, None, Some(code)),
        }
    };
    if let Some(next) = next_task {
        run_ws_worker_task(pool, cache, next);
    }
}

#[cfg(unix)]
fn run_ws_worker_task(pool: &WorkerPool, cache: &mut Option<WorkerCache>, mut task: WsWorkerTask) {
    loop {
        match task {
            WsWorkerTask::Message {
                ws_id,
                to,
                headers,
                payload,
                is_binary,
            } => {
                let start = Instant::now();
                let req = ParsedHttpRequest {
                    method: "POST".to_string(),
                    target: to,
                    http_1_1: true,
                    headers: crate::websocket::message_headers(&headers, is_binary),
                    body: payload,
                };
                let path = req.target.split('?').next().unwrap_or(&req.target);
                let mut dummy_buf = Vec::new();
                let outcome =
                    dispatch_vm_request(pool, cache, &req, path, false, &mut dummy_buf, &mut None);
                let (status, content_type, body) = match outcome {
                    DispatchOutcome::Unsent {
                        status,
                        content_type,
                        body,
                    } => (status, content_type, body),
                    _ => (
                        500,
                        Some("application/json".to_string()),
                        b"{\"error\":\"internal_server_error\"}".to_vec(),
                    ),
                };
                log_request(pool, "WS", path, status, start.elapsed());
                let next_task = match encode_reply_frame(content_type.as_deref(), &body) {
                    Ok(frame_opt) => pool.ws_hub.finish_dispatch(ws_id, frame_opt, None),
                    Err(code) => pool.ws_hub.finish_dispatch(ws_id, None, Some(code)),
                };
                if let Some(next) = next_task {
                    task = next;
                } else {
                    break;
                }
            }
            WsWorkerTask::Close {
                ws_id,
                path: close_path,
                mut headers,
                code,
            } => {
                let start = Instant::now();
                headers.push(("Content-Type".to_string(), "application/json".to_string()));
                let req = ParsedHttpRequest {
                    method: "POST".to_string(),
                    target: close_path,
                    http_1_1: true,
                    headers,
                    body: format!("{{\"code\":{code}}}").into_bytes(),
                };
                let path = req.target.split('?').next().unwrap_or(&req.target);
                let mut dummy_buf = Vec::new();
                let outcome =
                    dispatch_vm_request(pool, cache, &req, path, false, &mut dummy_buf, &mut None);
                let status = match outcome {
                    DispatchOutcome::Unsent { status, .. }
                    | DispatchOutcome::Completed { status, .. } => status,
                    DispatchOutcome::UpgradedSse { status }
                    | DispatchOutcome::UpgradedWebSocket { status } => status,
                };
                log_request(pool, "WS", path, status, start.elapsed());
                pool.ws_hub.finish_close(ws_id);
                break;
            }
        }
    }
}

#[cfg(unix)]
fn serve_connection(pool: &WorkerPool, cache: &mut Option<WorkerCache>, mut conn: HttpConn) {
    let _ = conn.stream.set_nonblocking(false);
    let _ = conn
        .stream
        .set_write_timeout(Some(Duration::from_micros(MO_LIMIT_API_WRITE_US)));
    let peer_ip = conn.peer_ip.clone();
    let mut stream_opt = Some(conn.stream);
    let mut buf = std::mem::take(&mut conn.buf);

    for req_idx in conn.req_idx..MO_LIMIT_API_KEEPALIVE_REQUESTS {
        if pool.is_stopping() {
            break;
        }
        let deadline = Instant::now() + Duration::from_micros(MO_LIMIT_API_READ_US);
        let mcp_paths = pool.current_gen().mcp_paths.clone();
        let req = {
            let Some(stream) = stream_opt.as_mut() else {
                break;
            };
            match read_http_request(stream, &mut buf, deadline, &mcp_paths) {
                Ok(mut r) => {
                    // Strip any client-supplied X-Mo-Peer-Ip so proxy/rate-limit logic sees only the socket peer.
                    r.headers
                        .retain(|(k, _)| !k.eq_ignore_ascii_case("x-mo-peer-ip"));
                    if let Some(ip) = &peer_ip {
                        r.headers.push(("X-Mo-Peer-Ip".to_string(), ip.clone()));
                    }
                    r
                }
                Err(code) => {
                    if code > 0 {
                        let err_str = match code {
                            408 => "request_timeout",
                            413 => "payload_too_large",
                            431 => "headers_too_large",
                            _ => "bad_request",
                        };
                        let _ =
                            send_json_status(stream, i64::from(code), err_str, None, false, false);
                    }
                    break;
                }
            }
        };

        let start = Instant::now();
        let req_path = req.target.split('?').next().unwrap_or(&req.target);
        let mut has_close = false;
        let mut has_ka = false;
        for (k, v) in &req.headers {
            if k.eq_ignore_ascii_case("connection") {
                for tok in v.split(',') {
                    let t = tok.trim();
                    if t.eq_ignore_ascii_case("close") {
                        has_close = true;
                    } else if t.eq_ignore_ascii_case("keep-alive") {
                        has_ka = true;
                    }
                }
            }
        }
        let keep_alive = !has_close
            && (req.http_1_1 || has_ka)
            && req_idx + 1 < MO_LIMIT_API_KEEPALIVE_REQUESTS
            && !pool.is_stopping();

        let outcome = {
            let insp_res = stream_opt.as_mut().and_then(|stream| {
                crate::api_admin::try_serve_dev_inspector(
                    pool,
                    &req.method,
                    req_path,
                    &req.headers,
                    keep_alive,
                    stream,
                )
            });
            if let Some((st, io_ok)) = insp_res {
                DispatchOutcome::Completed {
                    status: st,
                    keep_alive: io_ok && keep_alive,
                }
            } else {
                let static_res = {
                    let static_gen = pool.current_gen();
                    stream_opt.as_mut().and_then(|stream| {
                        try_serve_static_asset(
                            &static_gen,
                            &pool.data_dir,
                            &req,
                            req_path,
                            keep_alive,
                            stream,
                        )
                    })
                };
                if let Some((st, io_ok)) = static_res {
                    DispatchOutcome::Completed {
                        status: st,
                        keep_alive: io_ok && keep_alive,
                    }
                } else {
                    dispatch_vm_request(
                        pool,
                        cache,
                        &req,
                        req_path,
                        keep_alive,
                        &mut buf,
                        &mut stream_opt,
                    )
                }
            }
        };

        let (status, cont) = match outcome {
            DispatchOutcome::Completed { status, keep_alive } => (status, keep_alive),
            DispatchOutcome::UpgradedSse { status }
            | DispatchOutcome::UpgradedWebSocket { status }
            | DispatchOutcome::Unsent { status, .. } => (status, false),
        };

        log_request(pool, &req.method, req_path, status, start.elapsed());
        if !cont {
            break;
        }
        // Only loop inline when pipelined request bytes are already buffered; otherwise park the
        // idle keep-alive socket back on the OS poller so idle tabs never pin worker threads.
        if buf.is_empty() && !stream_opt.as_mut().is_some_and(ClientStream::has_plaintext) {
            if let Some(stream) = stream_opt.take()
                && req_idx + 1 < MO_LIMIT_API_KEEPALIVE_REQUESTS
                && !pool.is_stopping()
            {
                park(
                    pool,
                    HttpConn {
                        stream,
                        peer_ip,
                        buf,
                        req_idx: req_idx + 1,
                        idle_deadline: Instant::now()
                            + Duration::from_micros(MO_LIMIT_API_KEEPALIVE_IDLE_US),
                    },
                );
            }
            break;
        }
    }
}

#[cfg(unix)]
fn run_job_with_payload(
    pool: &WorkerPool,
    worker: &WorkerCache,
    generation: &ApiGeneration,
    name: &str,
    payload: &[u8],
) -> Result<(), (&'static str, String)> {
    let start = Instant::now();
    let defect = |reason: &str| ("defect", reason.to_string());
    let ran = (|| {
        let mut host =
            HostContext::stdio_with_root(Vec::new(), worker_env_vars(pool), Some(&pool.data_dir))
                .map_err(|_| defect("the data folder can't be opened"))?;
        host.enable_parallel_tasks();
        host.set_sqlite_pool(worker.sqlite_pool.clone());
        let mut proc = Process::new(&worker.image, pool.limits, host);
        let (Ok(job), Ok(payload_val)) = (
            proc.heap().alloc_text(name.to_string()),
            proc.heap().alloc_bytes(payload.to_vec()),
        ) else {
            return Err(defect("out of memory"));
        };
        let mut args = vec![job, payload_val];
        if !append_capability_and_actor_args(
            &mut proc,
            generation,
            &worker.image,
            generation.job_fn,
            2,
            &mut args,
        ) {
            return Err(defect("a capability can't be opened"));
        }
        match crate::call_with_budget_isolated(
            &mut proc,
            generation.job_fn,
            args,
            MO_LIMIT_API_JOB_WORK,
        )
        .0
        {
            Outcome::Returned(v) if v.as_tag() == 0 => Ok(()),
            Outcome::Returned(mo_heap::Value::ChoiceRef { payload, .. }) => {
                Err(("error", mo_heap::Value::Ref(payload).as_text().to_string()))
            }
            Outcome::Returned(_) => Err(("error", "the job returned Error".to_string())),
            Outcome::Failed(d) | Outcome::Stopped(d) => Err(defect(&d.reason)),
        }
    })();
    let _g = pool
        .log_mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    eprintln!(
        "mo serve: job: {} {} {} {:.2}ms",
        format_utc_now(),
        name,
        ran.as_ref().map_or_else(|(kind, _)| *kind, |()| "ok"),
        start.elapsed().as_secs_f64() * 1000.0
    );
    ran
}

#[cfg(unix)]
fn run_spawned_job(pool: &WorkerPool, cache: &mut Option<WorkerCache>, job: QueuedJob) {
    let _dispatch_guard = pool.enter_dispatch();
    let generation = pool.current_gen();
    if generation.id != job.generation {
        let _g = pool
            .log_mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        eprintln!(
            "mo serve: job: {} {} dropped generation_changed",
            format_utc_now(),
            job.name
        );
        return;
    }
    let eligible = generation
        .jobs
        .iter()
        .any(|jm| jm.name == job.name && !jm.has_schedule && !jm.on_start);
    if !eligible {
        return;
    }
    if let Some(worker) = ensure_worker_cache(cache, &generation, pool.limits) {
        let _ = run_job_with_payload(pool, worker, &generation, &job.name, &job.payload);
    }
}

#[cfg(unix)]
fn run_start_jobs(pool: &WorkerPool, generation: &ApiGeneration) -> Result<(), String> {
    let mut cache = None;
    for job in generation.jobs.iter().filter(|job| job.on_start) {
        let worker = ensure_worker_cache(&mut cache, generation, pool.limits)
            .ok_or("the compiled program can't be loaded")?;
        run_job_with_payload(pool, worker, generation, &job.name, b"null")
            .map_err(|(_, reason)| format!("job {} failed at start: {reason}", job.name))?;
    }
    Ok(())
}

#[cfg(unix)]
#[cfg(unix)]
fn job_worker_main(pool: Arc<WorkerPool>) {
    let mut cache: Option<WorkerCache> = None;
    let mut seen_gen_id = 0u64;
    let mut schedules: Vec<(String, u64, Instant)> = Vec::new();

    while !pool.is_stopping() {
        let sched_gen = pool.current_gen();
        if sched_gen.id != seen_gen_id {
            let now = Instant::now();
            let prev = std::mem::take(&mut schedules);
            for jm in &sched_gen.jobs {
                if jm.has_schedule {
                    let due = prev
                        .iter()
                        .find(|(n, iv, _)| n == &jm.name && *iv == jm.interval_us)
                        .map_or_else(
                            || now + Duration::from_micros(jm.interval_us),
                            |(_, _, d)| *d,
                        );
                    schedules.push((jm.name.clone(), jm.interval_us, due));
                }
            }
            seen_gen_id = sched_gen.id;
        }

        if schedules
            .iter()
            .any(|(_, _, next_due)| Instant::now() >= *next_due)
        {
            let _dispatch_guard = pool.enter_dispatch();
            let generation = pool.current_gen();
            if generation.id == seen_gen_id
                && let Some(worker) = ensure_worker_cache(&mut cache, &generation, pool.limits)
            {
                for (name, interval_us, next_due) in &mut schedules {
                    if pool.is_stopping() {
                        break;
                    }
                    if Instant::now() >= *next_due {
                        let _ = run_job_with_payload(&pool, worker, &generation, name, b"null");
                        *next_due = Instant::now() + Duration::from_micros(*interval_us);
                    }
                }
            }
        }

        let mut wait = if schedules.is_empty() {
            Duration::from_secs(60)
        } else {
            Duration::from_micros(MO_LIMIT_API_JOB_POLL_US)
        };
        let now = Instant::now();
        for (_, _, due) in &schedules {
            let rem = due.saturating_duration_since(now);
            if rem < wait {
                wait = rem;
            }
        }
        let guard = pool
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.stopping && !pool.is_stopping() && pool.current_gen().id == seen_gen_id {
            let _ = pool.job_cv.wait_timeout(guard, wait);
        }
    }
}

#[cfg(unix)]
enum WorkerItem {
    Conn(HttpConn),
    Ws(WsWorkerTask),
    Job(QueuedJob),
}

#[cfg(unix)]
fn next_worker_item(pool: &WorkerPool) -> Option<WorkerItem> {
    let mut guard = pool
        .queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if guard.stopping {
            return guard.ws_tasks.pop_front().map(WorkerItem::Ws);
        }
        for _ in 0..3 {
            let item = match guard.next_kind {
                0 => guard.conns.pop_front().map(WorkerItem::Conn),
                1 => guard.ws_tasks.pop_front().map(WorkerItem::Ws),
                _ => pool.try_pop_queued_job().map(WorkerItem::Job),
            };
            guard.next_kind = (guard.next_kind + 1) % 3;
            if item.is_some() {
                return item;
            }
        }
        guard = pool
            .queue_cv
            .wait(guard)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

#[cfg(unix)]
fn shutdown_pool_and_threads(
    pool: &WorkerPool,
    worker_handles: Vec<std::thread::JoinHandle<()>>,
    job_handle: Option<std::thread::JoinHandle<()>>,
) {
    pool.stopping.store(true, Ordering::Relaxed);
    pool.ws_hub.shutdown();
    {
        let mut g = pool
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.stopping = true;
        g.conns.clear();
        pool.queue_cv.notify_all();
        pool.job_cv.notify_all();
    }
    {
        let mut inbox = pool
            .keepalive_inbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inbox.clear();
        pool.keepalive_count.store(0, Ordering::Relaxed);
    }
    pool.sse_broker.shutdown();
    pool.sse_relay.shutdown();
    for h in worker_handles {
        let _ = h.join();
    }
    if let Some(jh) = job_handle {
        let _ = jh.join();
    }
}

#[cfg(unix)]
#[expect(
    clippy::too_many_arguments,
    reason = "coordinates store resolution and startup across declared durable actors"
)]
fn start_durable_hosts_with_io(
    data_dir: &Path,
    library: Option<&Path>,
    limits: Limits,
    cfg: &DurableHostSettings,
    specs: &[DurableActorSpec],
    durable_bundle: Option<&(Vec<u8>, [u8; 32])>,
    upgrade: bool,
    adopt: bool,
    migration: Option<&str>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> Result<BTreeMap<u32, Arc<DurableActorHost>>, i32> {
    let mut hosts = BTreeMap::new();
    if specs.is_empty() {
        return Ok(hosts);
    }
    let store_pairs: Vec<(u32, String)> = specs
        .iter()
        .map(|s| (s.svc_idx, s.actor_name.clone()))
        .collect();
    let store_layout = match resolve_durable_actor_stores(data_dir, &store_pairs) {
        Ok(v) => v,
        Err(msg) => {
            return Err(report_start_error(errors, &format!("mo serve: {msg}")));
        }
    };
    for (svc_idx, actor_name, db_path) in store_layout {
        let Some(spec) = specs.iter().find(|spec| spec.svc_idx == svc_idx) else {
            for host in hosts.values() {
                host.shutdown();
            }
            return Err(report_start_error(
                errors,
                "store layout contains an unbound actor",
            ));
        };
        let module_name = spec.module_name.clone();
        let actor_selector = Some(format!("{module_name}.{actor_name}"));
        let host = match DurableActorHost::start(
            DurableActorStartConfig {
                bundle_spec: crate::serve::OwnedDurableBundleSpec {
                    candidate: durable_bundle.cloned(),
                    actor: actor_selector.clone(),
                    db_path,
                    library: library.map(Path::to_path_buf),
                    upgrade,
                    adopt,
                    migration: migration.map(str::to_string),
                    unconfined: cfg.unconfined,
                    limits,
                    executable: cfg.executable.clone(),
                    build_digest: cfg.build_digest,
                    now_monotonic_us: 0,
                },
                actor_name,
                module_name,
                upgrade_actor_selector: actor_selector,
                descriptor: svc_idx,
                api_call_abi: spec.call_abi.clone(),
                authorities: cfg.authorities.clone(),
                upgrade_sync: Some(Arc::clone(&cfg.upgrade_sync)),
                on_stop_wake: Some(Arc::clone(&cfg.on_stop_wake)),
            },
            output,
            errors,
        ) {
            Ok(h) => h,
            Err(rc) => {
                for h in hosts.values() {
                    h.shutdown();
                }
                return Err(rc);
            }
        };
        hosts.insert(svc_idx, host);
    }
    Ok(hosts)
}

#[cfg(unix)]
fn start_durable_hosts(
    data_dir: &Path,
    library: Option<&Path>,
    limits: Limits,
    cfg: &DurableHostSettings,
    specs: &[DurableActorSpec],
    durable_bundle: Option<&(Vec<u8>, [u8; 32])>,
) -> Result<BTreeMap<u32, Arc<DurableActorHost>>, String> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    start_durable_hosts_with_io(
        data_dir,
        library,
        limits,
        cfg,
        specs,
        durable_bundle,
        durable_bundle.is_some(),
        durable_bundle.is_some(),
        None,
        &mut out,
        &mut err,
    )
    .map_err(|_| {
        let msg = String::from_utf8_lossy(&err).trim().to_string();
        if msg.is_empty() {
            "durable actor upgrade failed".to_string()
        } else {
            msg
        }
    })
}

/// Runs an HTTP/1.1 `api` server (`src/tools/api-server.c:mo_serve_maybe_api`), backing any
/// declared `durable actor` with [`crate::store::ServiceStore`] + [`crate::service_loop::ServiceLoop`]
/// + [`crate::protocol::server::ProtocolServer`].
#[cfg(unix)]
pub fn run_serve_api(
    opts: &ApiServeOptions<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    reset_signal();
    if let Err(e) = install_signal_handlers() {
        return report_start_error(
            errors,
            &format!("mo serve could not watch for stop signals: {e}"),
        );
    }

    let data_dir = opts.data_dir.unwrap_or_else(|| Path::new("."));
    match std::fs::metadata(data_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return report_start_error(
                errors,
                &format!(
                    "mo serve can't use the data folder {}: Not a directory",
                    data_dir.display()
                ),
            );
        }
        Err(e) => {
            return report_start_error(
                errors,
                &format!(
                    "mo serve can't use the data folder {}: {e}",
                    data_dir.display()
                ),
            );
        }
    }

    if let Err(reason) = crate::store_path::refuse_legacy_actor_store(data_dir) {
        return report_start_error(errors, &reason);
    }

    let mut checked_candidate = None;
    let (recorded_bundle, recorded_context): (Option<Vec<u8>>, Option<Vec<u8>>) =
        if opts.entry_file.is_none() {
            let db_path = match resolve_offline_actor_store(data_dir, opts.actor) {
                Ok(p) => p,
                Err(msg) => return report_start_error(errors, &format!("mo serve: {msg}")),
            };
            match read_program_from_file_recovering(&db_path) {
                Ok(Some(prog)) => (
                    Some(prog.bundle),
                    (!prog.context.is_empty()).then_some(prog.context),
                ),
                Ok(None) => {
                    let _ = writeln!(
                        errors,
                        "error E1419: this folder has no recorded program; provide a source file"
                    );
                    let _ = errors.flush();
                    return 1;
                }
                Err(st) => {
                    return report_start_error(
                        errors,
                        &format!("mo serve could not read {}: {st:?}", db_path.display()),
                    );
                }
            }
        } else if let (Some(entry), Some(migration)) = (opts.entry_file, opts.migration) {
            let mut sources = SourceMap::new();
            let mut diags = DiagBag::new();
            let Some(candidate) =
                bundle_from_path_opts(entry, opts.library, true, false, &mut diags, &mut sources)
            else {
                return write_diags_text(&sources, &mut diags, errors);
            };
            let selected = opts.actor.and_then(|name| {
                crate::store_path::resolve_actor_identity(&candidate.0, Some(name))
                    .map(|(_, name)| name)
            });
            if opts.actor.is_some() && selected.is_none() {
                return report_start_error(
                    errors,
                    "the selected durable actor is not in the candidate",
                );
            }
            let db = match resolve_offline_actor_store(data_dir, selected.as_deref()) {
                Ok(p) => p,
                Err(reason) => return report_start_error(errors, &reason),
            };
            let old = match read_program_from_file_recovering(&db) {
                Ok(Some(p)) => p,
                _ => {
                    return report_start_error(
                        errors,
                        "startup migration requires a readable recorded actor program",
                    );
                }
            };
            if crate::store_path::uses_retired_service(&old.bundle) {
                return report_start_error(errors, crate::store_path::RETIRED_STORE_MESSAGE);
            }
            let context = if old.source == candidate.1 {
                old.context
            } else {
                let mut sources = SourceMap::new();
                let Some(checked) = crate::upgrade::bundle::check_bundle_program_for(
                    &candidate.0,
                    Some(&old.bundle),
                    Some(migration),
                    Some(&old.context),
                    opts.library,
                    opts.actor,
                    &mut diags,
                    &mut sources,
                ) else {
                    return write_diags_text(&sources, &mut diags, errors);
                };
                let Some((context, _)) = crate::binary::compile_context::write_compile_context(
                    migration,
                    &checked.old_files,
                    None,
                ) else {
                    return report_start_error(
                        errors,
                        "could not encode the startup migration context",
                    );
                };
                context
            };
            let bundle = candidate.0.clone();
            checked_candidate = Some(candidate);
            (Some(bundle), Some(context))
        } else {
            (None, None)
        };

    // Phase A: lock-free compilation before opening any socket, SQLite store, or live actor.
    let (artifact, mut watched) = match compile_api_artifact(ApiCompileSpec {
        entry_file: opts.entry_file.map(<[u8]>::to_vec),
        bundle_bytes: recorded_bundle,
        compile_context: recorded_context,
        library: opts.library.map(Path::to_path_buf),
        limits: opts.limits,
        gen_id: 1,
        collect_watch: opts.watch && opts.entry_file.is_some(),
    }) {
        Ok(v) => v,
        Err((st, msg, _)) => {
            let _ = errors.write_all(&msg);
            let _ = errors.flush();
            return st;
        }
    };

    let tls = match opts.tls.map(|(cert, key)| TlsServerConfig::load(cert, key)) {
        Some(Err(reason)) => {
            return report_start_error(
                errors,
                &format!("mo serve can't use the TLS certificate or key: {reason}"),
            );
        }
        Some(Ok(cfg)) => Some(cfg),
        None => None,
    };

    let bind_host = opts.bind_host.unwrap_or("127.0.0.1");
    let ip: IpAddr = match bind_host.parse() {
        Ok(ip) => ip,
        Err(_) => {
            return report_start_error(
                errors,
                &format!("mo serve could not listen on {bind_host}: invalid address"),
            );
        }
    };
    if opts.inspector && !ip.is_loopback() {
        return report_start_error(
            errors,
            "mo serve: --inspector requires a loopback --bind address (127.0.0.1 or ::1); use --admin-socket in production",
        );
    }
    let requested_port = opts.port.unwrap_or(artifact.default_port);
    let listener = match TcpListener::bind(SocketAddr::new(ip, requested_port)) {
        Ok(l) => l,
        Err(e) => {
            return report_start_error(
                errors,
                &format!("mo serve could not listen on {bind_host}:{requested_port}: {e}"),
            );
        }
    };
    if let Some(ready_path) = opts.ready_file {
        crate::clear_ready_file(ready_path);
    }
    let actual_port = match listener.local_addr() {
        Ok(a) => a.port(),
        Err(e) => {
            return report_start_error(errors, &format!("mo serve could not get port: {e}"));
        }
    };
    let _ = listener.set_nonblocking(true);

    let (wake_read, wake_write) = match make_wake_pipe() {
        Ok(p) => p,
        Err(e) => {
            return report_start_error(
                errors,
                &format!("mo serve could not create poll wake pipe: {e}"),
            );
        }
    };
    let wake_write = Arc::new(wake_write);
    let upgrade_sync = Arc::new(PoolUpgradeSync::new());
    let admin_listener = match opts
        .admin_socket
        .map(crate::api_admin::BoundApiAdmin::bind)
        .transpose()
    {
        Ok(listener) => listener,
        Err(reason) => return report_start_error(errors, &reason),
    };
    let mut mcp_authorities = vec![
        format!("127.0.0.1:{actual_port}"),
        format!("localhost:{actual_port}"),
        format!("[::1]:{actual_port}"),
    ];
    if let Ok(address) = bind_host.parse::<std::net::IpAddr>()
        && !address.is_unspecified()
    {
        mcp_authorities.push(SocketAddr::new(address, actual_port).to_string());
    }
    if let Some(allowed) = opts.allow_host {
        mcp_authorities.push(allowed.to_string());
    }

    let wake_fd = Arc::clone(&wake_write);
    let durable_cfg = DurableHostSettings {
        authorities: mcp_authorities.clone(),
        upgrade_sync: Arc::clone(&upgrade_sync) as Arc<dyn crate::protocol::server::UpgradeSync>,
        on_stop_wake: Arc::new(move || wake_poller(&wake_fd)),
        unconfined: opts.unconfined,
        executable: opts.executable.clone(),
        build_digest: opts.build_digest,
    };
    let mut initial_durable_actors: BTreeMap<u32, Arc<DurableActorHost>> = BTreeMap::new();
    if !artifact.durable_specs.is_empty() {
        let candidate_bundle = checked_candidate.or_else(|| artifact.durable_bundle.clone());
        let store_pairs: Vec<(u32, String)> = artifact
            .durable_specs
            .iter()
            .map(|s| (s.svc_idx, s.actor_name.clone()))
            .collect();
        let mut store_layout = match resolve_durable_actor_stores(data_dir, &store_pairs) {
            Ok(v) => v,
            Err(msg) => return report_start_error(errors, &format!("mo serve: {msg}")),
        };
        let startup_change = opts.upgrade || opts.adopt;
        if startup_change && artifact.jobs.iter().any(|job| job.on_start) {
            return report_start_error(
                errors,
                "checked startup with `every start` jobs is not supported; use a live push instead",
            );
        }
        let selected = if let Some(selector) = opts.actor {
            let mut matches = artifact.durable_specs.iter().filter(|spec| {
                selector == spec.actor_name
                    || selector == format!("{}.{}", spec.module_name, spec.actor_name)
            });
            let selected = matches.next().filter(|_| matches.next().is_none());
            match selected {
                Some(spec) => Some(spec.svc_idx),
                None => {
                    return report_start_error(
                        errors,
                        "the selected durable actor is not uniquely bound to this API",
                    );
                }
            }
        } else if let [(idx, _, _)] = store_layout.as_slice() {
            Some(*idx)
        } else if startup_change {
            return report_start_error(
                errors,
                "pass --actor NAME for a checked startup with multiple durable actors",
            );
        } else {
            None
        };
        // Start and validate the other actors against their recorded programs before
        // the selected actor is allowed to commit its upgrade.
        if startup_change {
            store_layout.sort_by_key(|(idx, _, _)| Some(*idx) == selected);
        }

        for (svc_idx, actor_name, db_path) in store_layout {
            let Some(spec) = artifact.durable_specs.iter().find(|s| s.svc_idx == svc_idx) else {
                return report_start_error(errors, "store layout contains an unbound actor");
            };
            let module_name = spec.module_name.clone();
            let actor_selector = Some(format!("{module_name}.{actor_name}"));
            let change_this_actor = startup_change && Some(svc_idx) == selected;
            let use_recorded = opts.entry_file.is_none()
                || (startup_change && !change_this_actor && db_path.exists());
            let host = match DurableActorHost::start(
                DurableActorStartConfig {
                    bundle_spec: crate::serve::OwnedDurableBundleSpec {
                        candidate: if use_recorded {
                            None
                        } else {
                            candidate_bundle.clone()
                        },
                        actor: actor_selector.clone(),
                        db_path,
                        library: opts.library.map(Path::to_path_buf),
                        upgrade: change_this_actor && opts.upgrade,
                        adopt: change_this_actor && opts.adopt,
                        migration: opts
                            .migration
                            .filter(|_| change_this_actor)
                            .map(str::to_string),
                        unconfined: opts.unconfined,
                        limits: opts.limits,
                        executable: opts.executable.clone(),
                        build_digest: opts.build_digest,
                        now_monotonic_us: 0,
                    },
                    actor_name,
                    module_name,
                    upgrade_actor_selector: actor_selector,
                    descriptor: svc_idx,
                    api_call_abi: spec.call_abi.clone(),
                    authorities: mcp_authorities.clone(),
                    upgrade_sync: Some(Arc::clone(&durable_cfg.upgrade_sync)),
                    on_stop_wake: Some(Arc::clone(&durable_cfg.on_stop_wake)),
                },
                output,
                errors,
            ) {
                Ok(h) => h,
                Err(rc) => {
                    for h in initial_durable_actors.values() {
                        h.shutdown();
                    }
                    return rc;
                }
            };
            initial_durable_actors.insert(svc_idx, host);
        }
    }
    let initial_actors = if artifact.ephemeral_services.is_empty() {
        None
    } else {
        match SharedActorRuntime::start_with_states(
            Arc::clone(&artifact.wire),
            opts.limits,
            artifact.ephemeral_services.clone(),
            Vec::new(),
        ) {
            Ok(rt) => Some(rt),
            Err(err) => {
                for h in initial_durable_actors.values() {
                    h.shutdown();
                }
                return report_start_error(errors, &format!("mo serve did not start: {err}"));
            }
        }
    };

    let initial_gen =
        ApiGeneration::from_artifact(artifact, initial_actors, initial_durable_actors);

    let mut req_limits = opts.limits;
    req_limits.heap_size = MO_LIMIT_API_REQUEST_HEAP as usize;

    let sse_broker = match SseBroker::default_broker() {
        Ok(b) => b,
        Err(e) => {
            for h in initial_gen.durable_actors.values() {
                h.shutdown();
            }
            return report_start_error(
                errors,
                &format!("mo serve could not start SSE broker: {e}"),
            );
        }
    };
    let ws_sink_pool: Arc<OnceLock<Weak<WorkerPool>>> = Arc::new(OnceLock::new());
    let ws_sink_ref = Arc::clone(&ws_sink_pool);
    let ws_hub = match WsHub::default_hub(Arc::new(move |task| {
        if let Some(pool) = ws_sink_ref.get().and_then(Weak::upgrade) {
            pool.enqueue_ws_task(task);
        }
    })) {
        Ok(hub) => Arc::new(hub),
        Err(e) => {
            sse_broker.shutdown();
            for h in initial_gen.durable_actors.values() {
                h.shutdown();
            }
            return report_start_error(
                errors,
                &format!("mo serve could not start WebSocket hub: {e}"),
            );
        }
    };

    let (job_tx, job_rx) = std::sync::mpsc::sync_channel(MO_LIMIT_API_JOB_QUEUE as usize);
    let pool = Arc::new_cyclic(|self_weak| WorkerPool {
        self_weak: self_weak.clone(),
        active_gen: Mutex::new(Arc::new(initial_gen)),
        dispatch_gate: DispatchGate::new(),
        reload_pending: AtomicBool::new(false),
        queue: Mutex::new(WorkerQueueState {
            conns: VecDeque::new(),
            ws_tasks: VecDeque::new(),
            next_kind: 0,
            stopping: false,
        }),
        keepalive_inbox: Mutex::new(Vec::new()),
        keepalive_count: AtomicUsize::new(0),
        job_tx,
        job_rx: Mutex::new(job_rx),
        wake_write,
        queue_cv: Condvar::new(),
        job_cv: Condvar::new(),
        sse_broker,
        sse_relay: SseRelayPool::default_pool(),
        ws_hub,
        mcp_sessions: Mutex::new(VecDeque::new()),
        mcp_authorities,
        stopping: AtomicBool::new(false),
        data_dir: data_dir.to_path_buf(),
        bound_bind: bind_host.to_string(),
        bound_port: actual_port,
        library: opts.library.map(Path::to_path_buf),
        limits: req_limits,
        durable_cfg: OnceLock::new(),
        log_mutex: Mutex::new(()),
        recent_traces: Mutex::new(VecDeque::new()),
        record_dir: opts.record_dir.map(Path::to_path_buf),
        trace_counter: AtomicU64::new(0),
        telemetry: Mutex::new(crate::api_admin::ApiTelemetry::new()),
        inspector_enabled: opts.inspector,
        gen_counter: AtomicU64::new(1),
    });
    let _ = ws_sink_pool.set(Arc::downgrade(&pool));
    let _ = upgrade_sync.pool.set(Arc::downgrade(&pool));
    let _ = pool.durable_cfg.set(durable_cfg);

    if let Err(reason) = run_start_jobs(&pool, &pool.current_gen()) {
        pool.ws_hub.shutdown();
        pool.sse_broker.shutdown();
        pool.sse_relay.shutdown();
        for h in pool.current_gen().durable_actors.values() {
            h.shutdown();
        }
        return report_start_error(errors, &format!("mo serve did not start: {reason}"));
    }

    let admin_handle = if let Some(listener) = admin_listener {
        match listener.spawn(Arc::clone(&pool), opts.library.map(Path::to_path_buf)) {
            Ok(h) => Some(h),
            Err(err) => {
                pool.ws_hub.shutdown();
                pool.sse_broker.shutdown();
                pool.sse_relay.shutdown();
                for h in pool.current_gen().durable_actors.values() {
                    h.shutdown();
                }
                return report_start_error(errors, &format!("mo serve: {err}"));
            }
        }
    } else {
        None
    };

    let target_workers = opts
        .workers
        .unwrap_or(MO_LIMIT_API_WORKERS as u32)
        .clamp(1, MO_LIMIT_API_WORKERS_MAX as u32);

    let mut worker_handles = Vec::with_capacity(target_workers as usize);
    for _ in 0..target_workers {
        let p = Arc::clone(&pool);
        if let Ok(h) = std::thread::Builder::new()
            .name("mo-api-worker".to_string())
            .stack_size(2 << 20)
            .spawn(move || {
                let mut cache: Option<WorkerCache> = None;
                while let Some(item) = next_worker_item(&p) {
                    match item {
                        WorkerItem::Conn(conn) => serve_connection(&p, &mut cache, conn),
                        WorkerItem::Ws(task) => run_ws_worker_task(&p, &mut cache, task),
                        WorkerItem::Job(job) => run_spawned_job(&p, &mut cache, job),
                    }
                }
            })
        {
            worker_handles.push(h);
        }
    }

    let job_handle = {
        let p = Arc::clone(&pool);
        std::thread::Builder::new()
            .name("mo-api-jobs".to_string())
            .stack_size(2 << 20)
            .spawn(move || job_worker_main(p))
            .ok()
    };

    let scheme = if tls.is_some() { "https" } else { "http" };
    let listen_url = format!("{scheme}://{bind_host}:{actual_port}");
    if let Some(ready_path) = opts.ready_file
        && let Err(err) = crate::write_ready_file(ready_path, &listen_url, actual_port, data_dir)
    {
        shutdown_pool_and_threads(&pool, worker_handles, job_handle);
        if let Some(ah) = admin_handle {
            let _ = ah.join();
        }
        return report_start_error(
            errors,
            &format!("mo serve could not write ready file: {err}"),
        );
    }
    let _ready_guard = crate::ReadyFileGuard(opts.ready_file);

    if writeln!(output, "mo serve: listening on {listen_url}").is_err() || output.flush().is_err() {
        shutdown_pool_and_threads(&pool, worker_handles, job_handle);
        if let Some(ah) = admin_handle {
            let _ = ah.join();
        }
        return report_start_error(errors, "mo serve could not write its listening line");
    }

    let mut next_watch = Instant::now() + Duration::from_micros(MO_LIMIT_API_WATCH_POLL_US);
    let mut keepalive_conns: Vec<HttpConn> = Vec::new();
    let mut handshakes: Vec<HttpConn> = Vec::new();
    let enqueue_conn = |conn: HttpConn| {
        let mut g = pool
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.conns.len() < MO_LIMIT_API_QUEUE as usize {
            g.conns.push_back(conn);
            pool.queue_cv.notify_one();
        } else {
            drop(g);
            let mut s = conn.stream;
            if !s.needs_handshake() {
                let _ = send_json_status(&mut s, 503, "service_unavailable", None, false, false);
            }
        }
    };

    let mut exit_code = 0i32;
    while !is_signalled() {
        if pool.stopping.load(Ordering::Acquire) {
            exit_code = 1;
            break;
        }
        if let Some(code) = pool.stopped_actor_exit_code() {
            exit_code = code;
            break;
        }
        {
            let mut parked = pool
                .keepalive_inbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !parked.is_empty() {
                keepalive_conns.append(&mut *parked);
            }
        }
        let now = Instant::now();
        keepalive_conns.retain(|c| now < c.idle_deadline);
        handshakes.retain(|c| now < c.idle_deadline);
        while keepalive_conns.len() > MO_LIMIT_API_KEEPALIVE_CONNS as usize {
            if let Some((oldest_idx, _)) = keepalive_conns
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.idle_deadline)
            {
                keepalive_conns.swap_remove(oldest_idx);
            } else {
                break;
            }
        }
        pool.keepalive_count
            .store(keepalive_conns.len(), Ordering::Relaxed);

        if opts.watch && now >= next_watch {
            if watched.iter().any(WatchedFile::changed)
                && let Some(entry_raw) = opts.entry_file
            {
                match pool.reload_from_spec(entry_raw, opts.library, true) {
                    Ok((_, _, next_watch_files)) => {
                        watched = next_watch_files;
                        let _g = pool
                            .log_mutex
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let _ = writeln!(
                            errors,
                            "mo serve: reload: {}",
                            String::from_utf8_lossy(entry_raw)
                        );
                        let _ = errors.flush();
                    }
                    Err((diag_bytes, next_files)) => {
                        let _g = pool
                            .log_mutex
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let _ = errors.write_all(&diag_bytes);
                        let _ = errors.flush();
                        for w in &mut watched {
                            *w = WatchedFile::snapshot(w.path.clone());
                        }
                        for nf in next_files {
                            if let Some(w) = watched.iter_mut().find(|w| w.path == nf.path) {
                                *w = nf;
                            } else {
                                watched.push(nf);
                            }
                        }
                    }
                }
            }
            next_watch = Instant::now() + Duration::from_micros(MO_LIMIT_API_WATCH_POLL_US);
        }

        let now = Instant::now();
        let mut poll_wait = Duration::from_millis(200);
        if opts.watch {
            poll_wait = poll_wait.min(next_watch.saturating_duration_since(now));
        }
        for c in keepalive_conns.iter().chain(&handshakes) {
            poll_wait = poll_wait.min(c.idle_deadline.saturating_duration_since(now));
        }

        let tls_poll_start = 2 + keepalive_conns.len();
        let mut pfds: Vec<PollFd<'_>> = Vec::with_capacity(tls_poll_start + handshakes.len());
        pfds.push(PollFd::from_borrowed_fd(listener.as_fd(), PollFlags::IN));
        pfds.push(PollFd::from_borrowed_fd(wake_read.as_fd(), PollFlags::IN));
        for c in &keepalive_conns {
            pfds.push(PollFd::from_borrowed_fd(c.stream.as_fd(), PollFlags::IN));
        }

        for c in &handshakes {
            pfds.push(PollFd::from_borrowed_fd(
                c.stream.as_fd(),
                c.stream.handshake_interest(),
            ));
        }
        let wait_us = poll_wait.as_micros() as u64;
        let ts = Timespec {
            tv_sec: (wait_us / 1_000_000) as i64,
            tv_nsec: ((wait_us % 1_000_000) * 1_000) as i64,
        };
        if let Err(err) = poll(&mut pfds, Some(&ts)) {
            if err == Errno::INTR {
                continue;
            }
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }

        let listener_ready = pfds[0].revents().contains(PollFlags::IN);
        let wake_ready = pfds[1].revents().contains(PollFlags::IN);
        let mut ready_conns: Vec<(usize, PollFlags)> = Vec::new();
        for (idx, pfd) in pfds[..tls_poll_start].iter().enumerate().skip(2) {
            let rev = pfd.revents();
            if !rev.is_empty() {
                ready_conns.push((idx - 2, rev));
            }
        }
        let ready_tls: Vec<_> = pfds[tls_poll_start..]
            .iter()
            .enumerate()
            .filter_map(|(idx, fd)| (!fd.revents().is_empty()).then_some((idx, fd.revents())))
            .collect();
        drop(pfds);
        for (idx, flags) in ready_tls.into_iter().rev() {
            if flags.intersects(PollFlags::ERR | PollFlags::NVAL | PollFlags::HUP)
                || Instant::now() >= handshakes[idx].idle_deadline
            {
                handshakes.swap_remove(idx);
                continue;
            }
            match handshakes[idx].stream.advance_handshake() {
                Ok(false) => {}
                Ok(true) => {
                    let conn = handshakes.swap_remove(idx);
                    if conn.stream.set_nonblocking(false).is_ok() {
                        enqueue_conn(conn);
                    }
                }
                Err(_) => {
                    handshakes.swap_remove(idx);
                }
            }
        }

        if wake_ready {
            drain_wake_pipe(&wake_read);
        }

        if listener_ready {
            loop {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nodelay(true);
                        let peer_ip = tcp.peer_addr().ok().map(|addr| addr.ip().to_string());
                        let stream = if let Some(cfg) = &tls {
                            if handshakes.len() >= MO_LIMIT_API_TLS_CONNS as usize
                                || tcp.set_nonblocking(true).is_err()
                            {
                                continue;
                            }
                            let Some(stream) = cfg.wrap_stream(tcp) else {
                                continue;
                            };
                            stream
                        } else {
                            let _ = tcp.set_nonblocking(false);
                            ClientStream::Plain(tcp)
                        };
                        let timeout_us = if tls.is_some() {
                            MO_LIMIT_API_TLS_HANDSHAKE_US
                        } else {
                            MO_LIMIT_API_KEEPALIVE_IDLE_US
                        };
                        let conn = HttpConn {
                            stream,
                            peer_ip,
                            buf: Vec::new(),
                            req_idx: 0,
                            idle_deadline: Instant::now() + Duration::from_micros(timeout_us),
                        };
                        if tls.is_some() {
                            handshakes.push(conn);
                        } else {
                            enqueue_conn(conn);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        for (idx, rev) in ready_conns.into_iter().rev() {
            if rev.intersects(PollFlags::ERR | PollFlags::NVAL) {
                keepalive_conns.swap_remove(idx);
                continue;
            }
            let max_drain = MO_LIMIT_API_HEADER_BYTES as usize + 64;
            let read_res = {
                let conn = &mut keepalive_conns[idx];
                conn.stream.read_nonblocking_drain(&mut conn.buf, max_drain)
            };
            match read_res {
                Ok((_, eof)) => {
                    if !keepalive_conns[idx].buf.is_empty() {
                        let conn = keepalive_conns.swap_remove(idx);
                        let _ = conn.stream.set_nonblocking(false);
                        enqueue_conn(conn);
                    } else if eof {
                        keepalive_conns.swap_remove(idx);
                    }
                }
                Err(_) => {
                    keepalive_conns.swap_remove(idx);
                }
            }
        }
        pool.keepalive_count
            .store(keepalive_conns.len(), Ordering::Relaxed);
    }

    keepalive_conns.clear();
    pool.keepalive_count.store(0, Ordering::Relaxed);

    drop(listener);
    shutdown_pool_and_threads(&pool, worker_handles, job_handle);
    if let Some(ah) = admin_handle {
        let _ = ah.join();
    }
    let hosts: Vec<_> = pool
        .current_gen()
        .durable_actors
        .values()
        .cloned()
        .collect();
    for host in hosts {
        host.shutdown();
    }

    if exit_code == 0 {
        let _ = writeln!(errors, "mo serve: stop: a signal asked the server to stop");
        let _ = errors.flush();
    }
    exit_code
}
