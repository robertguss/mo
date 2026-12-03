//! Multi-worker HTTP/1.1 server for `api` blocks (`src/tools/api-server.c` parity).
//!
//! Handles `mo serve FILE` when the entry module declares an `api` block:
//! - HTTP/1.1 keep-alive, `Content-Length` & `Transfer-Encoding: chunked` body parsing
//! - Confined static asset mounts (`ETag`, `If-None-Match` 304, `Cache-Control`, MIME types)
//! - CORS headers, worker pool, request/job logging, background scheduled jobs, `--watch` reload
//! - Safe per-worker `mo_vm::Image` execution paired with a shared multi-worker live actor runtime

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use mo_bytecode::{Capability, load as decode_file};
use mo_check::{
    LibraryMode, LoadOptions, check_program, default_embedded_library, default_library_root,
    load_bundle_with_library, load_program_bytes,
};
use mo_codegen::compile_services;
use mo_core::check_program_services;
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_CLI_CHECK_SIZE, MO_LIMIT_API_BODY_BYTES, MO_LIMIT_API_CHUNK_OVERHEAD_BYTES,
    MO_LIMIT_API_HEADER_BYTES, MO_LIMIT_API_HEADERS, MO_LIMIT_API_JOB_POLL_US,
    MO_LIMIT_API_JOB_WORK, MO_LIMIT_API_KEEPALIVE_CONNS, MO_LIMIT_API_KEEPALIVE_IDLE_US,
    MO_LIMIT_API_KEEPALIVE_REQUESTS, MO_LIMIT_API_MCP_BODY_BYTES, MO_LIMIT_API_QUEUE,
    MO_LIMIT_API_READ_US, MO_LIMIT_API_REQUEST_HEAP, MO_LIMIT_API_REQUEST_WORK,
    MO_LIMIT_API_SSE_PUBLISH_PER_RESPONSE, MO_LIMIT_API_WATCH_POLL_US, MO_LIMIT_API_WORKERS,
    MO_LIMIT_API_WORKERS_MAX, MO_LIMIT_API_WRITE_US, MO_LIMIT_API_WS_IDLE_US,
    MO_LIMIT_API_WS_MESSAGE_BYTES, MO_LIMIT_HOST_PATH_SIZE, MO_LIMIT_MCP_SESSION_ID_BYTES,
    MO_LIMIT_MCP_SESSIONS, MO_LIMIT_STATIC_FILE_BYTES, MO_SOURCE_STACK_SIZE,
};
use mo_host::HostContext;
#[cfg(unix)]
use mo_host::SqlitePool;
use mo_lower::lower_services;
use mo_syntax::{SyntaxKind, parse_module};
use mo_vm::{Image, Limits, Outcome, Process, SharedActorRuntime};

use crate::binary::bundle::read_bundle;
use crate::binary::hex_encode;
#[cfg(unix)]
use crate::durable_actors::{
    ActorCallAbi, DurableActorHost, DurableActorStartConfig, actor_call_abi,
};
use crate::listener::signals::{install_signal_handlers, is_signalled, reset_signal};
use crate::sse_broker::{
    SSE_PUBLISH_HEADER, SSE_SUBSCRIBE_HEADER, SseBroker, SsePublishSpec, SseSubscribeSpec,
    encode_http_chunk, parse_publish_header, parse_subscribe_header,
};
use crate::sse_relay::{SSE_RELAY_HEADER, SseRelayPool, SseRelaySpec, parse_relay_header};
use crate::store::history::read_program_from_file_recovering;
use crate::store_path::{
    inspect_bundle_actors, resolve_durable_actor_stores, resolve_offline_actor_store,
};
use crate::upgrade::bundle::bundle_from_path_opts;
use crate::websocket::{Step, WEBSOCKET_HEADER, WebSocket};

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

#[derive(Clone)]
pub(crate) struct DurableActorSpec {
    pub(crate) svc_idx: u32,
    pub(crate) actor_name: String,
    pub(crate) module_name: String,
    #[cfg(unix)]
    call_abi: ActorCallAbi,
}

#[derive(Clone)]
pub(crate) struct ApiGeneration {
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
    pub(crate) actors: Option<Arc<SharedActorRuntime>>,
    pub(crate) durable_specs: Vec<DurableActorSpec>,
    #[cfg(unix)]
    pub(crate) durable_actors: BTreeMap<u32, Arc<DurableActorHost>>,
}

#[derive(Clone)]
struct WatchedFile {
    path: PathBuf,
    exists: bool,
    size: u64,
    mtime: Option<SystemTime>,
}

impl WatchedFile {
    fn snapshot(path: PathBuf) -> Self {
        match std::fs::metadata(&path) {
            Ok(meta) => Self {
                path,
                exists: true,
                size: meta.len(),
                mtime: meta.modified().ok(),
            },
            Err(_) => Self {
                path,
                exists: false,
                size: 0,
                mtime: None,
            },
        }
    }

    fn changed(&self) -> bool {
        let cur = Self::snapshot(self.path.clone());
        cur.exists != self.exists || cur.size != self.size || cur.mtime != self.mtime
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

type ApiCompileResult = Result<(ApiGeneration, Vec<WatchedFile>), (i32, Vec<u8>, Vec<WatchedFile>)>;

struct ApiCompileSpec {
    entry_file: Option<Vec<u8>>,
    bundle_bytes: Option<Vec<u8>>,
    compile_context: Option<Vec<u8>>,
    library: Option<PathBuf>,
    limits: Limits,
    gen_id: u64,
    collect_watch: bool,
    initial_states: Vec<mo_vm::ExportedActorState>,
    #[cfg(unix)]
    existing_durable: BTreeMap<String, Arc<DurableActorHost>>,
}

fn compile_api_generation(spec: ApiCompileSpec) -> ApiCompileResult {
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
        initial_states,
        #[cfg(unix)]
        existing_durable,
    } = spec;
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
        let m = load_program_bytes(&mut sources, entry_raw.as_slice(), &load_opts, &mut diags);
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

    let mut watched = Vec::new();
    if collect_watch && let Some(ref entry_raw) = entry_file {
        let mut seen = Vec::<PathBuf>::new();
        let entry_p = PathBuf::from(String::from_utf8_lossy(entry_raw).into_owned());
        seen.push(entry_p.clone());
        watched.push(WatchedFile::snapshot(entry_p));
        for idx in 0..sources.len() {
            if let Some(f) = sources.get(idx) {
                let p = PathBuf::from(f.path_lossy().as_ref());
                if p.exists() && !seen.contains(&p) {
                    seen.push(p.clone());
                    watched.push(WatchedFile::snapshot(p));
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
    #[cfg(unix)]
    let mut durable_actors: BTreeMap<u32, Arc<DurableActorHost>> = BTreeMap::new();

    for &svc_idx in &actor_services {
        if mo_vm::is_durable_actor_service(img.file(), svc_idx as usize) {
            let svc = &program.services[svc_idx as usize];
            let module_name = program.modules.module(svc.module).name.clone();
            let actor_name = svc
                .actor_symbol
                .map(|sym| program.interfaces.symbol(sym).name.clone())
                .unwrap_or_else(|| module_name.clone());
            #[cfg(unix)]
            if let Some(existing) = existing_durable.get(&format!("{module_name}.{actor_name}")) {
                durable_actors.insert(svc_idx, Arc::clone(existing));
            }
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

    let actors = if ephemeral_services.is_empty() {
        None
    } else {
        match SharedActorRuntime::start_with_states(
            Arc::clone(&wire),
            limits,
            ephemeral_services,
            initial_states,
        ) {
            Ok(rt) => Some(rt),
            Err(err) => {
                let msg = format!("bug: {err}\n").into_bytes();
                return Err((70, msg, watched));
            }
        }
    };

    let generation = {
        use sha2::{Digest, Sha256};
        let mut sha = Sha256::new();
        sha.update(wire.as_slice());
        let digest: [u8; 32] = sha.finalize().into();
        ApiGeneration {
            id: gen_id,
            entry_source: entry_source_str,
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
            actors,
            durable_specs,
            #[cfg(unix)]
            durable_actors,
        }
    };
    Ok((generation, watched))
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

fn send_json_status(
    stream: &mut TcpStream,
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

fn read_http_request(
    stream: &mut TcpStream,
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
    stream: &mut TcpStream,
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
    stream: TcpStream,
    peer_ip: Option<String>,
    buf: Vec<u8>,
    req_idx: u64,
    idle_deadline: Instant,
    websocket: Option<WebSocket>,
}

#[cfg(unix)]
fn make_wake_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "linux")]
    {
        rustix::pipe::pipe_with(
            rustix::pipe::PipeFlags::NONBLOCK | rustix::pipe::PipeFlags::CLOEXEC,
        )
        .map_err(|e| std::io::Error::from_raw_os_error(e.raw_os_error()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let to_io = |e: Errno| std::io::Error::from_raw_os_error(e.raw_os_error());
        let (read, write) = rustix::pipe::pipe().map_err(to_io)?;
        for fd in [&read, &write] {
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC).map_err(to_io)?;
            let flags = rustix::fs::fcntl_getfl(fd).map_err(to_io)?;
            rustix::fs::fcntl_setfl(fd, flags | rustix::fs::OFlags::NONBLOCK).map_err(to_io)?;
        }
        Ok((read, write))
    }
}

#[cfg(unix)]
fn wake_poller(wake_write: &OwnedFd) {
    let _ = rustix::io::write(wake_write, &[1u8]);
}

#[cfg(unix)]
fn drain_wake_pipe(wake_read: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        match rustix::io::read(wake_read, &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(_) => break,
        }
    }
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

struct DispatchGateState {
    in_flight: usize,
    quiescing: bool,
    staged: Option<Arc<ApiGeneration>>,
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

    fn set_staged(&self, next_gen: Arc<ApiGeneration>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .staged = Some(next_gen);
    }

    fn take_staged(&self) -> Option<Arc<ApiGeneration>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .staged
            .take()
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

pub(crate) struct WorkerPool {
    pub(crate) active_gen: Mutex<Arc<ApiGeneration>>,
    dispatch_gate: DispatchGate,
    reload_pending: AtomicBool,
    queue: Mutex<(VecDeque<HttpConn>, bool)>,
    idle_parked: Mutex<Vec<HttpConn>>,
    wake_write: Arc<OwnedFd>,
    queue_cv: Condvar,
    job_cv: Condvar,
    sse_broker: SseBroker,
    sse_relay: SseRelayPool,
    mcp_sessions: Mutex<VecDeque<(String, String)>>,
    mcp_authorities: Vec<String>,
    stopping: AtomicBool,
    pub(crate) data_dir: PathBuf,
    pub(crate) bound_bind: String,
    pub(crate) bound_port: u16,
    library: Option<PathBuf>,
    limits: Limits,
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
        self.idle_parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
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

    pub(crate) fn stage_bundle(
        &self,
        bundle_bytes: &[u8],
        context_bytes: Option<&[u8]>,
        actor: Option<&str>,
    ) -> Result<(), String> {
        let prev = self.current_gen();
        let exported = prev
            .actors
            .as_ref()
            .map(|rt| rt.export_states())
            .unwrap_or_default();
        let existing_durable = Self::collect_existing_durable(&prev);
        let next_id = self.gen_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let (next_gen, _) = compile_api_generation(ApiCompileSpec {
            entry_file: None,
            bundle_bytes: Some(bundle_bytes.to_vec()),
            compile_context: context_bytes.map(<[u8]>::to_vec),
            library: self.library.clone(),
            limits: self.limits,
            gen_id: next_id,
            collect_watch: false,
            initial_states: exported,
            existing_durable,
        })
        .map_err(|(_, diag, _)| String::from_utf8_lossy(&diag).trim().to_string())?;
        check_durable_reload(&prev, &next_gen, actor)?;
        run_start_jobs(self, &next_gen)?;
        self.dispatch_gate.set_staged(Arc::new(next_gen));
        Ok(())
    }

    pub(crate) fn commit_staged_bundle(self: &Arc<Self>) {
        let _permit = ReloadPermit(&self.reload_pending);
        let Some(arc_next) = self.dispatch_gate.take_staged() else {
            self.dispatch_gate.finish_quiesce(true);
            return;
        };
        #[cfg(unix)]
        for (&svc_idx, host) in &arc_next.durable_actors {
            host.set_descriptor(svc_idx);
        }
        {
            let mut ag = self
                .active_gen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *ag = Arc::clone(&arc_next);
        }
        self.job_cv.notify_all();
        self.dispatch_gate.finish_quiesce(false);
    }

    pub(crate) fn hot_reload(
        &self,
        entry_file: &[u8],
        library: Option<&Path>,
    ) -> Result<(u64, Vec<String>), String> {
        let _permit = self
            .reserve_reload()
            .ok_or("another API reload is in progress")?;
        let prev = self.current_gen();
        let exported = prev
            .actors
            .as_ref()
            .map(|rt| rt.export_states())
            .unwrap_or_default();
        let existing_durable = Self::collect_existing_durable(&prev);
        let preserved_names: Vec<String> = exported.iter().map(|e| e.name.clone()).collect();
        let next_id = self.gen_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let (next_gen, _) = compile_api_generation(ApiCompileSpec {
            entry_file: Some(entry_file.to_vec()),
            bundle_bytes: None,
            compile_context: None,
            library: library.map(Path::to_path_buf),
            limits: self.limits,
            gen_id: next_id,
            collect_watch: false,
            initial_states: exported,
            existing_durable,
        })
        .map_err(|(_, diag, _)| String::from_utf8_lossy(&diag).trim().to_string())?;
        check_durable_reload(&prev, &next_gen, None)?;
        run_start_jobs(self, &next_gen)?;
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
        {
            let mut ag = self
                .active_gen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *ag = Arc::new(next_gen);
        }
        self.job_cv.notify_all();
        Ok((next_id, actual_preserved))
    }
}

#[cfg(unix)]
fn check_durable_reload(
    previous: &ApiGeneration,
    next: &ApiGeneration,
    upgraded_actor: Option<&str>,
) -> Result<(), String> {
    if previous.durable_specs.len() != next.durable_specs.len() {
        return Err(
            "durable actor bindings changed; restart the API to change its actor layout".into(),
        );
    }
    for after in &next.durable_specs {
        let Some(before) = previous.durable_specs.iter().find(|before| {
            before.actor_name == after.actor_name && before.module_name == after.module_name
        }) else {
            return Err(
                "durable actor bindings changed; restart the API to change its actor layout".into(),
            );
        };
        let name = format!("{}.{}", after.module_name, after.actor_name);
        if !next.durable_actors.contains_key(&after.svc_idx) {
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
        stream: TcpStream,
        socket: WebSocket,
    },
    Unsent {
        status: i32,
        body: Vec<u8>,
    },
}

#[cfg(unix)]
fn send_error_status_opt(stream_opt: &mut Option<TcpStream>, code: i64, err_code: &str) {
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
    let trace = recorder.finish(outcome, total_steps);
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
fn dispatch_vm_request(
    pool: &WorkerPool,
    generation: &ApiGeneration,
    worker: &WorkerCache,
    req: &ParsedHttpRequest,
    req_path: &str,
    keep_alive: bool,
    stream_opt: &mut Option<TcpStream>,
) -> DispatchOutcome {
    let is_mcp_route = generation.mcp_paths.iter().any(|p| p == req_path);
    if is_mcp_route {
        if !mcp_admitted(
            &req.headers,
            &pool.mcp_authorities,
            generation.cors.as_deref(),
        ) {
            send_error_status_opt(stream_opt, 403, "forbidden_authority");
            return DispatchOutcome::Completed {
                status: 403,
                keep_alive: false,
            };
        }
        if req.body.len() > MCP_MAX_BODY_BYTES {
            send_error_status_opt(stream_opt, 413, "payload_too_large");
            return DispatchOutcome::Completed {
                status: 413,
                keep_alive: false,
            };
        }
        if matches!(req.method.as_str(), "POST" | "DELETE")
            && let Some((_, sid)) = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("mcp-session-id"))
            && !pool.has_mcp_session(req_path, sid.trim())
        {
            send_error_status_opt(stream_opt, 404, "session_not_found");
            return DispatchOutcome::Completed {
                status: 404,
                keep_alive: false,
            };
        }
    }

    let websocket_accept = crate::websocket::accept_key(&req.method, &req.headers);
    if websocket_accept.is_some()
        && !crate::websocket::origin_allowed(&req.headers, generation.cors.as_deref())
    {
        send_error_status_opt(stream_opt, 403, "forbidden_origin");
        return DispatchOutcome::Completed {
            status: 403,
            keep_alive: false,
        };
    }
    let image = &worker.image;
    let env_vars = worker_env_vars(pool);
    let mut host = match HostContext::stdio_with_root(Vec::new(), env_vars, Some(&pool.data_dir)) {
        Ok(h) => h,
        Err(_) => {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            };
        }
    };
    host.set_sqlite_pool(worker.sqlite_pool.clone());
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
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    };
    args.push(m_val);
    let Ok(t_val) = proc.heap().alloc_text(req.target.clone()) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    };
    args.push(t_val);

    let list_ty = fn_def.parameters[2].ty;
    let pair_ty = image.file().types.get(list_ty).parameters[0];
    let Some(pair_layout) = image.file().types.find_tuple_layout(pair_ty) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    };
    let mut hdr_items = VecDeque::with_capacity(req.headers.len());
    for (k, v) in &req.headers {
        let Ok(kv) = proc.heap().alloc_text(k.clone()) else {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            };
        };
        let Ok(vv) = proc.heap().alloc_text(v.clone()) else {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            };
        };
        let Ok(pair) = proc
            .heap()
            .construct(&image.file().types, pair_layout, vec![kv, vv])
        else {
            send_error_status_opt(stream_opt, 500, "internal_server_error");
            return DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            };
        };
        hdr_items.push_back(pair);
    }
    let Ok(hdr_list) = proc.heap().alloc_list(hdr_items) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    };
    args.push(hdr_list);

    let Ok(body_val) = proc.heap().alloc_bytes(req.body.clone()) else {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
    };
    args.push(body_val);

    if !append_capability_and_actor_args(
        &mut proc,
        generation,
        image,
        generation.wire_fn,
        4,
        &mut args,
    ) {
        send_error_status_opt(stream_opt, 500, "internal_server_error");
        return DispatchOutcome::Completed {
            status: 500,
            keep_alive: false,
        };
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
            return DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            };
        }
    };

    let mut status_code = proc.heap().extract_field(&result, 0).as_int();
    if !(100..=599).contains(&status_code) {
        status_code = 500;
    }
    let res_headers_val = proc.heap().extract_field(&result, 1);
    let res_body_val = proc.heap().extract_field(&result, 2);
    let res_headers = res_headers_val.as_list();
    let res_body = res_body_val.as_bytes();
    if status_code >= 500 {
        finish_api_trace(
            pool,
            &recorder,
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
    let is_head = req.method.eq_ignore_ascii_case("HEAD");
    let no_body = (100..200).contains(&status_code) || status_code == 204 || status_code == 304;
    let effective_ka = keep_alive && status_code < 500;

    let mut subscribe_spec: Option<SseSubscribeSpec> = None;
    let mut relay_spec: Option<SseRelaySpec> = None;
    let mut publishes: Vec<SsePublishSpec> = Vec::new();
    let mut websocket_to: Option<String> = None;
    let mut mcp_session_action: Option<String> = None;
    let mut mcp_session_close_id: Option<String> = None;
    let mut has_content_type = false;
    let mut has_cache_control = false;
    let mut has_accel_buffering = false;

    let mut head = format!(
        "HTTP/1.1 {status_code} {}\r\n",
        status_reason_phrase(status_code)
    );
    for pair in res_headers {
        let name_val = proc.heap().extract_field(pair, 0);
        let val_val = proc.heap().extract_field(pair, 1);
        let name = name_val.as_text();
        let val = val_val.as_text();
        if name.eq_ignore_ascii_case(MCP_OPEN_SESSION_HEADER) {
            mcp_session_action = Some(val.trim().to_string());
            continue;
        }
        if name.eq_ignore_ascii_case(MCP_SESSION_ID_HEADER) {
            mcp_session_close_id = Some(val.trim().to_string());
            continue;
        }
        if name.eq_ignore_ascii_case(SSE_SUBSCRIBE_HEADER) {
            if let Some(spec) = parse_subscribe_header(val) {
                subscribe_spec = Some(spec);
            }
            continue;
        }
        if name.eq_ignore_ascii_case(WEBSOCKET_HEADER) {
            websocket_to = Some(val.to_string());
            continue;
        }
        if name.eq_ignore_ascii_case(SSE_RELAY_HEADER) {
            if proc.host().is_sse_relay_authorized(val)
                && let Some(spec) = parse_relay_header(val)
            {
                relay_spec = Some(spec);
            }
            continue;
        }
        if name.eq_ignore_ascii_case(SSE_PUBLISH_HEADER) {
            if publishes.len() < MO_LIMIT_API_SSE_PUBLISH_PER_RESPONSE as usize
                && let Some(ev) = parse_publish_header(val)
            {
                publishes.push(ev);
            }
            continue;
        }
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        if name.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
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
        && let Some(to) = websocket_to
    {
        let Some(stream) = stream_opt.take() else {
            return DispatchOutcome::Completed {
                status: 500,
                keep_alive: false,
            };
        };
        let topics = subscribe_spec.map(|spec| spec.topics).unwrap_or_default();
        let outcome = upgrade_websocket(pool, req, stream, head, to, websocket_accept, topics);
        if matches!(outcome, DispatchOutcome::UpgradedWebSocket { .. }) {
            pool.sse_broker.publish(&publishes);
        }
        return outcome;
    }

    if status_code == 200
        && !is_head
        && let Some(sub_spec) = subscribe_spec
    {
        if !has_content_type {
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
            initial_wire.extend_from_slice(&encode_http_chunk(res_body));
        }
        if let Some(stream) = stream_opt.take() {
            match pool
                .sse_broker
                .register_client(stream, initial_wire, sub_spec)
            {
                Ok(()) => {
                    if !publishes.is_empty() {
                        pool.sse_broker.publish(&publishes);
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
        && let Some(r_spec) = relay_spec
    {
        if !has_content_type {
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
            initial_wire.extend_from_slice(&encode_http_chunk(res_body));
        }
        if let Some(stream) = stream_opt.take() {
            match pool.sse_relay.spawn(stream, initial_wire, r_spec) {
                Ok(()) => {
                    if !publishes.is_empty() {
                        pool.sse_broker.publish(&publishes);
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

    if status_allows_sse_publish(status_code) && !publishes.is_empty() {
        pool.sse_broker.publish(&publishes);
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
        return DispatchOutcome::Unsent {
            status: status_code as i32,
            body: res_body.to_vec(),
        };
    };
    let mut sent = stream.write_all(head.as_bytes()).is_ok();
    if sent && !no_body && !is_head && !res_body.is_empty() {
        sent = stream.write_all(res_body).is_ok();
    }
    if sent {
        sent = stream.flush().is_ok();
    }
    DispatchOutcome::Completed {
        status: status_code as i32,
        keep_alive: sent && effective_ka,
    }
}

#[cfg(unix)]
fn upgrade_websocket(
    pool: &WorkerPool,
    req: &ParsedHttpRequest,
    mut stream: TcpStream,
    head: String,
    to: String,
    accept: Option<String>,
    topics: Vec<String>,
) -> DispatchOutcome {
    let refuse = |stream: &mut TcpStream, status: i32, wire: &[u8]| {
        let _ = stream.write_all(wire);
        DispatchOutcome::Completed {
            status,
            keep_alive: false,
        }
    };
    if !to.starts_with('/') || to.bytes().any(|b| b.is_ascii_control() || b == b' ') {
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
    let handshake = format!(
        "{head}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let registered = stream.try_clone().ok().and_then(|writer| {
        pool.sse_broker
            .register_websocket(writer, handshake.into_bytes(), topics)
    });
    let Some((id, alive)) = registered else {
        return refuse(
            &mut stream,
            503,
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    };
    DispatchOutcome::UpgradedWebSocket {
        stream,
        socket: WebSocket {
            id,
            _alive: alive,
            to,
            headers: crate::websocket::message_headers(&req.headers),
            partial: None,
        },
    }
}

#[cfg(unix)]
fn park(pool: &WorkerPool, conn: HttpConn) {
    let _ = conn.stream.set_nonblocking(true);
    pool.idle_parked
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
fn answer_message(
    pool: &WorkerPool,
    cache: &mut Option<WorkerCache>,
    socket: &WebSocket,
    message: Vec<u8>,
) -> Vec<u8> {
    let start = Instant::now();
    let req = ParsedHttpRequest {
        method: "POST".to_string(),
        target: socket.to.clone(),
        http_1_1: true,
        headers: socket.headers.clone(),
        body: message,
    };
    let path = req.target.split('?').next().unwrap_or(&req.target);
    let outcome = {
        let _dispatch_guard = pool.enter_dispatch();
        let generation = pool.current_gen();
        ensure_worker_cache(cache, &generation, pool.limits).map(|worker| {
            dispatch_vm_request(pool, &generation, worker, &req, path, false, &mut None)
        })
    };
    let (status, body) = match outcome {
        Some(DispatchOutcome::Unsent { status, body }) => (status, body),
        _ => (500, b"{\"error\":\"internal_server_error\"}".to_vec()),
    };
    log_request(pool, "WS", path, status, start.elapsed());
    body
}

#[cfg(unix)]
fn serve_websocket(pool: &WorkerPool, cache: &mut Option<WorkerCache>, mut conn: HttpConn) {
    let Some(mut socket) = conn.websocket.take() else {
        return;
    };
    let _ = conn.stream.set_nonblocking(true);
    let mut chunk = [0u8; 16 << 10];
    match conn.stream.read(&mut chunk) {
        Ok(0) => return,
        Ok(n) => conn.buf.extend_from_slice(&chunk[..n]),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) => {}
        Err(_) => return,
    }
    while let Some(step) = socket.step(&mut conn.buf) {
        let (frame, finish) = match step {
            Step::Nothing => continue,
            Step::Send(frame) => (frame, false),
            Step::Close(code) => (crate::websocket::close_frame(code), true),
            Step::Message(message) => match answer_message(pool, cache, &socket, message) {
                body if body.is_empty() => continue,
                body if body.len() > MO_LIMIT_API_WS_MESSAGE_BYTES as usize => {
                    (crate::websocket::close_frame(1011), true)
                }
                body => {
                    let opcode = match std::str::from_utf8(&body) {
                        Ok(_) => crate::websocket::TEXT,
                        Err(_) => crate::websocket::BINARY,
                    };
                    (crate::websocket::frame(opcode, &body), false)
                }
            },
        };
        if !pool.sse_broker.send_to(socket.id, frame, finish) || finish {
            return;
        }
    }
    conn.websocket = Some(socket);
    conn.idle_deadline = Instant::now() + Duration::from_micros(MO_LIMIT_API_WS_IDLE_US);
    park(pool, conn);
}

#[cfg(unix)]
fn serve_connection(pool: &WorkerPool, cache: &mut Option<WorkerCache>, mut conn: HttpConn) {
    if conn.websocket.is_some() {
        return serve_websocket(pool, cache, conn);
    }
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
                    let _dispatch_guard = pool.enter_dispatch();
                    let generation = pool.current_gen();
                    if let Some(worker) = ensure_worker_cache(cache, &generation, pool.limits) {
                        dispatch_vm_request(
                            pool,
                            &generation,
                            worker,
                            &req,
                            req_path,
                            keep_alive,
                            &mut stream_opt,
                        )
                    } else {
                        send_error_status_opt(&mut stream_opt, 500, "internal_server_error");
                        DispatchOutcome::Completed {
                            status: 500,
                            keep_alive: false,
                        }
                    }
                }
            }
        };

        let (status, cont) = match outcome {
            DispatchOutcome::Completed { status, keep_alive } => (status, keep_alive),
            DispatchOutcome::UpgradedSse { status } | DispatchOutcome::Unsent { status, .. } => {
                (status, false)
            }
            DispatchOutcome::UpgradedWebSocket { stream, socket } => {
                log_request(pool, &req.method, req_path, 101, start.elapsed());
                return serve_websocket(
                    pool,
                    cache,
                    HttpConn {
                        stream,
                        peer_ip,
                        buf,
                        req_idx: 0,
                        idle_deadline: Instant::now(),
                        websocket: Some(socket),
                    },
                );
            }
        };

        log_request(pool, &req.method, req_path, status, start.elapsed());
        if !cont {
            break;
        }
        // Only loop inline when pipelined request bytes are already buffered; otherwise park the
        // idle keep-alive socket back on the OS poller so idle tabs never pin worker threads.
        if buf.is_empty() {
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
                        websocket: None,
                    },
                );
            }
            break;
        }
    }
}

#[cfg(unix)]
fn run_job(
    pool: &WorkerPool,
    worker: &WorkerCache,
    generation: &ApiGeneration,
    name: &str,
) -> Result<(), (&'static str, String)> {
    let start = Instant::now();
    let defect = |reason: &str| ("defect", reason.to_string());
    let ran = (|| {
        let mut host =
            HostContext::stdio_with_root(Vec::new(), worker_env_vars(pool), Some(&pool.data_dir))
                .map_err(|_| defect("the data folder can't be opened"))?;
        host.set_sqlite_pool(worker.sqlite_pool.clone());
        let mut proc = Process::new(&worker.image, pool.limits, host);
        let (Ok(job), Ok(payload)) = (
            proc.heap().alloc_text(name.to_string()),
            proc.heap().alloc_text("null".to_string()),
        ) else {
            return Err(defect("out of memory"));
        };
        let mut args = vec![job, payload];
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
fn run_start_jobs(pool: &WorkerPool, generation: &ApiGeneration) -> Result<(), String> {
    let mut cache = None;
    for job in generation.jobs.iter().filter(|job| job.on_start) {
        let _dispatch_guard = pool.enter_dispatch();
        let worker = ensure_worker_cache(&mut cache, generation, pool.limits)
            .ok_or("the compiled program can't be loaded")?;
        run_job(pool, worker, generation, &job.name)
            .map_err(|(_, reason)| format!("job {} failed at start: {reason}", job.name))?;
    }
    Ok(())
}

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
                        let _ = run_job(&pool, worker, &generation, name);
                        *next_due = Instant::now() + Duration::from_micros(*interval_us);
                    }
                }
            }
        }

        let mut wait = Duration::from_micros(MO_LIMIT_API_JOB_POLL_US);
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
        if !guard.1 && !pool.is_stopping() {
            let _ = pool.job_cv.wait_timeout(guard, wait);
        }
    }
}

#[cfg(unix)]
fn shutdown_pool_and_threads(
    pool: &WorkerPool,
    worker_handles: Vec<std::thread::JoinHandle<()>>,
    job_handle: Option<std::thread::JoinHandle<()>>,
) {
    pool.stopping.store(true, Ordering::Relaxed);
    {
        let mut g = pool
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.1 = true;
        pool.queue_cv.notify_all();
        pool.job_cv.notify_all();
    }
    {
        let mut parked = pool
            .idle_parked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        parked.clear();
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

    let (mut initial_gen, mut watched) = match compile_api_generation(ApiCompileSpec {
        entry_file: opts.entry_file.map(<[u8]>::to_vec),
        bundle_bytes: recorded_bundle,
        compile_context: recorded_context,
        library: opts.library.map(Path::to_path_buf),
        limits: opts.limits,
        gen_id: 1,
        collect_watch: opts.watch && opts.entry_file.is_some(),
        initial_states: Vec::new(),
        existing_durable: BTreeMap::new(),
    }) {
        Ok(v) => v,
        Err((st, msg, _)) => {
            let _ = errors.write_all(&msg);
            let _ = errors.flush();
            return st;
        }
    };

    let tls = match opts
        .tls
        .map(|(cert, key)| crate::tls_front::TlsFront::load(cert, key))
    {
        Some(Err(reason)) => {
            return report_start_error(
                errors,
                &format!("mo serve can't use the TLS certificate or key: {reason}"),
            );
        }
        Some(Ok(front)) => Some(front),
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
    let requested_port = opts.port.unwrap_or(initial_gen.default_port);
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

    if !initial_gen.durable_specs.is_empty() {
        let candidate_bundle = if checked_candidate.is_some() {
            checked_candidate
        } else if let Some(entry_raw) = opts.entry_file {
            let mut b_sources = SourceMap::new();
            let mut b_diags = DiagBag::new();
            match bundle_from_path_opts(
                entry_raw,
                opts.library,
                true,
                false,
                &mut b_diags,
                &mut b_sources,
            ) {
                Some(pair) => Some(pair),
                None => {
                    let _ = write_diags_text(&b_sources, &mut b_diags, errors);
                    return 1;
                }
            }
        } else {
            None
        };

        let store_pairs: Vec<(u32, String)> = initial_gen
            .durable_specs
            .iter()
            .map(|s| (s.svc_idx, s.actor_name.clone()))
            .collect();
        let mut store_layout = match resolve_durable_actor_stores(data_dir, &store_pairs) {
            Ok(v) => v,
            Err(msg) => return report_start_error(errors, &format!("mo serve: {msg}")),
        };
        let startup_change = opts.upgrade || opts.adopt;
        if startup_change && initial_gen.jobs.iter().any(|job| job.on_start) {
            return report_start_error(
                errors,
                "checked startup with `every start` jobs is not supported; use a live push instead",
            );
        }
        let selected = if let Some(selector) = opts.actor {
            let mut matches = initial_gen.durable_specs.iter().filter(|spec| {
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

        let upgrade_sync_trait: Arc<dyn crate::protocol::server::UpgradeSync> =
            Arc::clone(&upgrade_sync) as Arc<dyn crate::protocol::server::UpgradeSync>;
        let wake_fd = Arc::clone(&wake_write);
        let on_stop_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_poller(&wake_fd);
        });

        for (svc_idx, actor_name, db_path) in store_layout {
            let Some(spec) = initial_gen
                .durable_specs
                .iter()
                .find(|s| s.svc_idx == svc_idx)
            else {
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
                    upgrade_sync: Some(Arc::clone(&upgrade_sync_trait)),
                    on_stop_wake: Some(Arc::clone(&on_stop_wake)),
                },
                output,
                errors,
            ) {
                Ok(h) => h,
                Err(rc) => {
                    for h in initial_gen.durable_actors.values() {
                        h.shutdown();
                    }
                    return rc;
                }
            };
            initial_gen.durable_actors.insert(svc_idx, host);
        }
    }

    let mut req_limits = opts.limits;
    req_limits.heap_size = MO_LIMIT_API_REQUEST_HEAP as usize;

    let sse_broker = match SseBroker::default_broker() {
        Ok(b) => b,
        Err(e) => {
            return report_start_error(
                errors,
                &format!("mo serve could not start SSE broker: {e}"),
            );
        }
    };
    let pool = Arc::new(WorkerPool {
        active_gen: Mutex::new(Arc::new(initial_gen)),
        dispatch_gate: DispatchGate::new(),
        reload_pending: AtomicBool::new(false),
        queue: Mutex::new((VecDeque::new(), false)),
        idle_parked: Mutex::new(Vec::new()),
        wake_write,
        queue_cv: Condvar::new(),
        job_cv: Condvar::new(),
        sse_broker,
        sse_relay: SseRelayPool::default_pool(),
        mcp_sessions: Mutex::new(VecDeque::new()),
        mcp_authorities,
        stopping: AtomicBool::new(false),
        data_dir: data_dir.to_path_buf(),
        bound_bind: bind_host.to_string(),
        bound_port: actual_port,
        library: opts.library.map(Path::to_path_buf),
        limits: req_limits,
        log_mutex: Mutex::new(()),
        recent_traces: Mutex::new(VecDeque::new()),
        record_dir: opts.record_dir.map(Path::to_path_buf),
        trace_counter: AtomicU64::new(0),
        telemetry: Mutex::new(crate::api_admin::ApiTelemetry::new()),
        inspector_enabled: opts.inspector,
        gen_counter: AtomicU64::new(1),
    });
    let _ = upgrade_sync.pool.set(Arc::downgrade(&pool));

    if let Err(reason) = run_start_jobs(&pool, &pool.current_gen()) {
        return report_start_error(errors, &format!("mo serve did not start: {reason}"));
    }

    let admin_handle = if let Some(listener) = admin_listener {
        match listener.spawn(Arc::clone(&pool), opts.library.map(Path::to_path_buf)) {
            Ok(h) => Some(h),
            Err(err) => {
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
                loop {
                    let stream = {
                        let mut guard = p
                            .queue
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        while guard.0.is_empty() && !guard.1 {
                            guard = p
                                .queue_cv
                                .wait(guard)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if let Some(s) = guard.0.pop_front() {
                            s
                        } else {
                            break;
                        }
                    };
                    serve_connection(&p, &mut cache, stream);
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
    let mut idle_conns: Vec<HttpConn> = Vec::new();
    let queue_full = || {
        let queued = pool
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queued.0.len() >= MO_LIMIT_API_QUEUE as usize
    };
    let enqueue_conn = |conn: HttpConn| {
        let mut g = pool
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.0.len() < MO_LIMIT_API_QUEUE as usize {
            g.0.push_back(conn);
            pool.queue_cv.notify_one();
        } else {
            drop(g);
            let mut s = conn.stream;
            let _ = send_json_status(&mut s, 503, "service_unavailable", None, false, false);
        }
    };

    let mut exit_code = 0i32;
    while !is_signalled() {
        if let Some(code) = pool.stopped_actor_exit_code() {
            exit_code = code;
            break;
        }
        {
            let mut parked = pool
                .idle_parked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !parked.is_empty() {
                idle_conns.append(&mut *parked);
            }
        }
        let now = Instant::now();
        idle_conns.retain(|c| now < c.idle_deadline);
        while idle_conns.len() > MO_LIMIT_API_KEEPALIVE_CONNS as usize {
            if let Some((oldest_idx, _)) = idle_conns
                .iter()
                .enumerate()
                .min_by_key(|(_, c)| c.idle_deadline)
            {
                idle_conns.swap_remove(oldest_idx);
            } else {
                break;
            }
        }

        if opts.watch && now >= next_watch {
            if watched.iter().any(WatchedFile::changed)
                && let Some(_permit) = pool.reserve_reload()
            {
                let prev = pool.current_gen();
                let exported = prev
                    .actors
                    .as_ref()
                    .map(|rt| rt.export_states())
                    .unwrap_or_default();
                let existing_durable = WorkerPool::collect_existing_durable(&prev);
                let next_id = pool.gen_counter.fetch_add(1, Ordering::Relaxed) + 1;
                match compile_api_generation(ApiCompileSpec {
                    entry_file: opts.entry_file.map(<[u8]>::to_vec),
                    bundle_bytes: None,
                    compile_context: None,
                    library: opts.library.map(Path::to_path_buf),
                    limits: opts.limits,
                    gen_id: next_id,
                    collect_watch: true,
                    initial_states: exported,
                    existing_durable,
                })
                .and_then(|(next_gen, files)| {
                    match check_durable_reload(&prev, &next_gen, None)
                        .and_then(|()| run_start_jobs(&pool, &next_gen))
                    {
                        Ok(()) => Ok((next_gen, files)),
                        Err(reason) => Err((
                            1,
                            format!("mo serve: reload refused: {reason}\n").into_bytes(),
                            files,
                        )),
                    }
                }) {
                    Ok((next_gen, next_watch_files)) => {
                        for (&idx, host) in &next_gen.durable_actors {
                            host.set_descriptor(idx);
                        }
                        {
                            let mut ag = pool
                                .active_gen
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            *ag = Arc::new(next_gen);
                        }
                        watched = next_watch_files;
                        pool.job_cv.notify_all();
                        let _g = pool
                            .log_mutex
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let _ = writeln!(
                            errors,
                            "mo serve: reload: {}",
                            opts.entry_file
                                .map(|b| String::from_utf8_lossy(b).into_owned())
                                .unwrap_or_else(|| "<recorded>".to_string())
                        );
                        let _ = errors.flush();
                    }
                    Err((_, diag_bytes, next_files)) => {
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
                            if !watched.iter().any(|w| w.path == nf.path) {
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
        for c in &idle_conns {
            poll_wait = poll_wait.min(c.idle_deadline.saturating_duration_since(now));
        }

        let mut pfds: Vec<PollFd<'_>> = Vec::with_capacity(2 + idle_conns.len());
        pfds.push(PollFd::from_borrowed_fd(listener.as_fd(), PollFlags::IN));
        pfds.push(PollFd::from_borrowed_fd(wake_read.as_fd(), PollFlags::IN));
        for c in &idle_conns {
            pfds.push(PollFd::from_borrowed_fd(c.stream.as_fd(), PollFlags::IN));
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
        for (idx, pfd) in pfds.iter().enumerate().skip(2) {
            let rev = pfd.revents();
            if !rev.is_empty() {
                ready_conns.push((idx - 2, rev));
            }
        }
        drop(pfds);

        if wake_ready {
            drain_wake_pipe(&wake_read);
        }

        if listener_ready {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_nonblocking(false);
                        let peer_ip = stream.peer_addr().ok().map(|addr| addr.ip().to_string());
                        let stream = match &tls {
                            Some(front) => match front.accept(stream) {
                                Some(plain) => plain,
                                None => continue,
                            },
                            None => stream,
                        };
                        enqueue_conn(HttpConn {
                            stream,
                            peer_ip,
                            buf: Vec::new(),
                            req_idx: 0,
                            idle_deadline: Instant::now()
                                + Duration::from_micros(MO_LIMIT_API_KEEPALIVE_IDLE_US),
                            websocket: None,
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        let mut peek_buf = [0u8; 1];
        let mut waiting = false;
        for (idx, rev) in ready_conns.into_iter().rev() {
            if rev.intersects(PollFlags::ERR | PollFlags::NVAL) {
                idle_conns.swap_remove(idx);
                continue;
            }
            match idle_conns[idx].stream.peek(&mut peek_buf) {
                Ok(0) => {
                    idle_conns.swap_remove(idx);
                }
                Ok(_) if idle_conns[idx].websocket.is_some() && queue_full() => waiting = true,
                Ok(_) => {
                    let conn = idle_conns.swap_remove(idx);
                    let _ = conn.stream.set_nonblocking(false);
                    enqueue_conn(conn);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    idle_conns.swap_remove(idx);
                }
            }
        }
        if waiting {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    idle_conns.clear();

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
