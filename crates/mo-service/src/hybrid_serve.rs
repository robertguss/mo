use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mo_base::{
    DiagBag, DisplayMetrics, RenderFormat, SourceMap, TerminalEncoding, render_diagnostic_default,
};
use mo_bytecode::{BytecodeFile, FunctionKind, load as load_bytecode};
use mo_def::limits::{MO_LIMIT_UPGRADE_RESTART_HEAP, MO_LIMIT_UPGRADE_RESTART_WORK};
use mo_host::HostContext;
use mo_host::http_server::HttpListenerPool;
use mo_vm::{
    ActorBackend, ControlledOutcome, Image, Limits, Process, is_durable_actor_service,
    render_defect,
};

use crate::durable_actors::{DurableActorHost, DurableActorStartConfig, actor_call_abi};
use crate::listener::signals::{install_signal_handlers, is_signalled, reset_signal};
use crate::listener::{Listener, ListenerStatus};
use crate::protocol::server::UpgradeSync;
use crate::serve::OwnedDurableBundleSpec;
use crate::store::history::read_store_identity;
use crate::store_path::{
    discover_durable_actor_stores, inspect_bundle_actor_records, inspect_bundle_actors,
    refuse_legacy_actor_store, resolve_durable_actor_stores,
};
use crate::upgrade::bundle::{bundle_from_path, compile_bundle_for};

const UNICODE_METRICS: DisplayMetrics = DisplayMetrics {
    next_grapheme: mo_prim::unicode16::next_grapheme_bytes,
    display_width: mo_prim::unicode16::display_width_bytes,
};

pub struct HybridServeOptions<'a> {
    pub entry_file: Option<&'a [u8]>,
    pub data_dir: &'a Path,
    pub port: Option<u16>,
    pub bind: Option<&'a str>,
    pub allow_host: Option<&'a str>,
    pub admin_socket: Option<&'a Path>,
    pub ready_file: Option<&'a Path>,
    pub library: Option<&'a Path>,
    pub upgrade: bool,
    pub adopt: bool,
    pub migration: Option<&'a str>,
    pub unconfined: bool,
    pub limits: Limits,
    pub executable: PathBuf,
    pub build_digest: [u8; 32],
}

#[must_use]
pub fn probe_entry_hybrid(entry_path: &[u8], library: Option<&Path>) -> bool {
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let Some((bundle, _)) = bundle_from_path(entry_path, library, true, &mut diags, &mut sources)
    else {
        return false;
    };
    inspect_bundle_actors(&bundle).is_some_and(|(has_main, actors)| has_main && !actors.is_empty())
}

#[must_use]
pub fn probe_data_dir_hybrid(data_dir: &Path, actor: Option<&str>) -> bool {
    if refuse_legacy_actor_store(data_dir).is_err() || actor.is_some() {
        return false;
    }
    let Ok(stores) = discover_durable_actor_stores(data_dir) else {
        return false;
    };
    let Some((_, first_path)) = stores.first() else {
        return false;
    };
    let Ok((_, Some(prog))) = read_store_identity(first_path, true) else {
        return false;
    };
    inspect_bundle_actors(&prog.bundle)
        .is_some_and(|(has_main, actors)| has_main && !actors.is_empty())
}

#[derive(Clone)]
struct Generation {
    wire: Vec<u8>,
    main_fn: u32,
    actors_by_name: HashMap<String, u32>,
}

struct CoordinatorState {
    active: Generation,
    pending: Option<Generation>,
    quiescing: bool,
    main_running: bool,
}

struct HybridCoordinator {
    state: Mutex<CoordinatorState>,
    cv: Condvar,
    main_drain: Arc<AtomicBool>,
    actor_stopped: Arc<AtomicBool>,
    library: Option<PathBuf>,
    build_digest: [u8; 32],
    actor_hosts: Mutex<Vec<Arc<DurableActorHost>>>,
}

impl HybridCoordinator {
    fn new(initial: Generation, library: Option<PathBuf>, build_digest: [u8; 32]) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CoordinatorState {
                active: initial,
                pending: None,
                quiescing: false,
                main_running: false,
            }),
            cv: Condvar::new(),
            main_drain: Arc::new(AtomicBool::new(false)),
            actor_stopped: Arc::new(AtomicBool::new(false)),
            library,
            build_digest,
            actor_hosts: Mutex::new(Vec::new()),
        })
    }

    fn set_actor_hosts(&self, hosts: Vec<Arc<DurableActorHost>>) {
        let mut guard = self
            .actor_hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = hosts;
    }

    fn is_quiescing(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.quiescing || self.main_drain.load(Ordering::Acquire)
    }

    fn acquire_next_generation(&self) -> Option<Generation> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if is_signalled() || self.actor_stopped.load(Ordering::Acquire) {
                return None;
            }
            if !guard.quiescing && !self.main_drain.load(Ordering::Acquire) {
                guard.main_running = true;
                return Some(guard.active.clone());
            }
            let (next_guard, _) = self
                .cv
                .wait_timeout(guard, Duration::from_millis(20))
                .unwrap_or_else(PoisonError::into_inner);
            guard = next_guard;
        }
    }

    fn finish_generation(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.main_running = false;
        self.cv.notify_all();
    }
}

impl UpgradeSync for HybridCoordinator {
    fn prepare(&self, bundle: &[u8], context: &[u8], actor: Option<&str>) -> Result<(), String> {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let selected_actor = actor.map(str::to_string).or_else(|| {
            inspect_bundle_actors(bundle).and_then(|(_, names)| names.into_iter().next())
        });
        let existing_ctx = (!context.is_empty()).then_some(context);
        let compiled = compile_bundle_for(
            bundle,
            None,
            None,
            existing_ctx,
            self.library.as_deref(),
            self.build_digest,
            selected_actor.as_deref(),
            &mut diags,
            &mut sources,
        )
        .ok_or_else(|| format_diags_to_string(&sources, &mut diags))?;
        let generation = extract_generation(bundle, compiled.wire, compiled.image.file())?;
        let hosts = self
            .actor_hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for host in hosts.iter() {
            if !generation.actors_by_name.contains_key(host.actor_name()) {
                return Err(format!(
                    "candidate program removed durable actor `{}`",
                    host.actor_name()
                ));
            }
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.pending = Some(generation);
        Ok(())
    }

    fn begin_quiesce(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.quiescing = true;
        self.main_drain.store(true, Ordering::Release);
    }

    fn in_flight(&self) -> usize {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        usize::from(guard.main_running)
    }

    fn prepare_activation(&self) -> Result<(), String> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.pending.is_some() {
            Ok(())
        } else {
            Err("no staged candidate generation".to_string())
        }
    }

    fn commit(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(next) = guard.pending.take() {
            let hosts = self
                .actor_hosts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for host in hosts.iter() {
                if let Some(&idx) = next.actors_by_name.get(host.actor_name()) {
                    host.set_descriptor(idx);
                }
            }
            guard.active = next;
        }
        guard.quiescing = false;
        self.main_drain.store(false, Ordering::Release);
        self.cv.notify_all();
    }

    fn abort(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.pending = None;
        guard.quiescing = false;
        self.main_drain.store(false, Ordering::Release);
        self.cv.notify_all();
    }
}

fn find_main_entry(file: &BytecodeFile) -> Option<u32> {
    let mod0 = file.string(file.modules.first()?.name);
    let want = format!("{mod0}.main.entry");
    file.functions.iter().enumerate().find_map(|(i, f)| {
        (f.module == 0 && f.kind == FunctionKind::Function && file.string(f.name) == want)
            .then_some(i as u32)
    })
}

fn extract_durable_actors(bundle: &[u8], file: &BytecodeFile) -> Vec<(u32, String, String)> {
    let declared = inspect_bundle_actor_records(bundle)
        .map(|(_, pairs)| pairs)
        .unwrap_or_default();
    let mut out = Vec::new();
    for (idx, svc) in file.services.iter().enumerate() {
        if !is_durable_actor_service(file, idx) {
            continue;
        }
        let module = file
            .modules
            .get(svc.module as usize)
            .map_or_else(String::new, |m| file.string(m.name).to_string());
        let name = declared
            .iter()
            .find(|(m, _)| m == &module)
            .map_or_else(|| module.clone(), |(_, n)| n.clone());
        out.push((idx as u32, name, module));
    }
    out
}

fn extract_generation(
    bundle: &[u8],
    wire: Vec<u8>,
    file: &BytecodeFile,
) -> Result<Generation, String> {
    let main_fn =
        find_main_entry(file).ok_or_else(|| "compiled program has no main function".to_string())?;
    let mut actors_by_name = HashMap::new();
    for (idx, name, _) in extract_durable_actors(bundle, file) {
        actors_by_name.insert(name, idx);
    }
    Ok(Generation {
        wire,
        main_fn,
        actors_by_name,
    })
}

fn load_generation_image(wire: &[u8]) -> Result<Image, String> {
    let bc = load_bytecode(wire).map_err(|e| format!("bytecode failed verification: {e}"))?;
    let init_limits = Limits {
        heap_size: MO_LIMIT_UPGRADE_RESTART_HEAP as usize,
        ..Limits::default()
    };
    Image::init_bounded(bc, init_limits, MO_LIMIT_UPGRADE_RESTART_WORK).map_err(|b| {
        let raw = mo_vm::render_defect_raw(&b.0, &b.1);
        format!("bug: {raw}")
    })
}

fn format_diags_to_string(sources: &SourceMap, diags: &mut DiagBag) -> String {
    diags.sort();
    let mut out = String::new();
    for d in diags.items() {
        if let Ok(buf) = render_diagnostic_default(
            sources,
            d,
            RenderFormat::Text,
            TerminalEncoding::Utf8,
            UNICODE_METRICS,
        ) {
            out.push_str(&String::from_utf8_lossy(&buf));
        } else {
            out.push_str(&format!("error E{:04}: {}\n", d.code as u16, d.message));
        }
    }
    if out.is_empty() {
        out.push_str("candidate program failed to compile");
    }
    out
}

struct InitialBundle {
    candidate: Option<(Vec<u8>, [u8; 32])>,
    bundle: Vec<u8>,
    old_bundle: Option<Vec<u8>>,
    context: Option<Vec<u8>>,
}

fn load_initial_bundle(
    opts: &HybridServeOptions<'_>,
    errors: &mut dyn Write,
) -> Result<InitialBundle, i32> {
    if let Some(entry_raw) = opts.entry_file {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let Some((bundle, digest)) =
            bundle_from_path(entry_raw, opts.library, true, &mut diags, &mut sources)
        else {
            let text = format_diags_to_string(&sources, &mut diags);
            let _ = write!(errors, "{text}");
            let _ = errors.flush();
            return Err(1);
        };
        let mut old_bundle = None;
        let mut context = None;
        if let Ok(stores) = discover_durable_actor_stores(opts.data_dir)
            && let Some((_, first_path)) = stores.first()
            && let Ok((_, Some(prog))) = read_store_identity(first_path, true)
        {
            if opts.upgrade && opts.migration.is_some() {
                old_bundle = Some(prog.bundle);
            }
            if !prog.context.is_empty() {
                context = Some(prog.context);
            }
        }
        return Ok(InitialBundle {
            candidate: Some((bundle.clone(), digest)),
            bundle,
            old_bundle,
            context,
        });
    }
    let stores = match discover_durable_actor_stores(opts.data_dir) {
        Ok(s) => s,
        Err(msg) => {
            let _ = writeln!(errors, "mo serve: {msg}");
            return Err(1);
        }
    };
    let Some((_, first_path)) = stores.first() else {
        let _ = writeln!(
            errors,
            "mo serve: {} has no recorded program; provide a source file",
            opts.data_dir.display()
        );
        return Err(1);
    };
    match read_store_identity(first_path, true) {
        Ok((_, Some(prog))) => Ok(InitialBundle {
            candidate: None,
            bundle: prog.bundle,
            old_bundle: None,
            context: (!prog.context.is_empty()).then_some(prog.context),
        }),
        Ok((_, None)) => {
            let _ = writeln!(
                errors,
                "mo serve: {} has no recorded program; provide a source file",
                first_path.display()
            );
            Err(1)
        }
        Err(err) => {
            let _ = writeln!(
                errors,
                "mo serve: could not read {}: {err:?}",
                first_path.display()
            );
            Err(1)
        }
    }
}

struct MultiAdminMux {
    stop: Arc<AtomicBool>,
    path: PathBuf,
    handle: Option<JoinHandle<()>>,
}

impl Drop for MultiAdminMux {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn read_admin_http_request(stream: &mut UnixStream) -> Result<Vec<u8>, String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if buf.len() > 65536 {
            return Err("admin request headers too large".to_string());
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("admin read failed: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF reading admin request".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..head_end]);
    let content_len = head_str
        .lines()
        .skip(1)
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    if content_len > 4 * 1024 * 1024 {
        return Err("admin request body too large".to_string());
    }
    while buf.len() < head_end + content_len {
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("admin body read failed: {e}"))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

fn header_actor_selector(req: &[u8]) -> Option<String> {
    let head_end = req.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head_str = std::str::from_utf8(&req[..head_end]).ok()?;
    for line in head_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("x-mo-actor")
        {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn start_multi_admin_mux(
    sock_path: &Path,
    hosts: Vec<Arc<DurableActorHost>>,
    errors: &mut dyn Write,
) -> Result<MultiAdminMux, i32> {
    let _ = std::fs::remove_file(sock_path);
    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(
                errors,
                "error E1409: mo serve could not open admin socket at {}: {e}",
                sock_path.display()
            );
            return Err(1);
        }
    };
    let _ = std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let Ok(req) = read_admin_http_request(&mut client) else {
                        continue;
                    };
                    let selector = header_actor_selector(&req);
                    let target = match selector.as_deref() {
                        Some(sel) => hosts.iter().find(|h| h.matches_selector(sel)),
                        None if hosts.len() == 1 => hosts.first(),
                        None => None,
                    };
                    let Some(host) = target else {
                        let names: Vec<&str> = hosts.iter().map(|h| h.actor_name()).collect();
                        let msg = format!(
                            "multiple durable actors exist ({}); pass --actor NAME",
                            names.join(", ")
                        );
                        let body = format!(
                            "{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":-32602,\"message\":\"{msg}\"}}}}"
                        );
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = client.write_all(resp.as_bytes());
                        let _ = client.flush();
                        continue;
                    };
                    if let Ok(mut backend) = host.forward_admin_http(&req) {
                        let _ = std::io::copy(&mut backend, &mut client);
                        let _ = client.flush();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    Ok(MultiAdminMux {
        stop,
        path: sock_path.to_path_buf(),
        handle: Some(handle),
    })
}

fn open_admin_listener(
    path: Option<&Path>,
    errors: &mut dyn Write,
) -> Result<Option<Listener>, i32> {
    let Some(sock_path) = path else {
        return Ok(None);
    };
    match Listener::open_unix(sock_path) {
        Ok(l) => Ok(Some(l)),
        Err(ListenerStatus::Config) => {
            let _ = writeln!(
                errors,
                "error E1409: mo serve could not open admin socket at {}: the socket path is empty or longer than UNIX_PATH_MAX",
                sock_path.display()
            );
            Err(1)
        }
        Err(st) => {
            let _ = writeln!(
                errors,
                "error E1409: mo serve could not open admin socket at {}: {}",
                sock_path.display(),
                st.text().unwrap_or("open failed")
            );
            Err(1)
        }
    }
}

fn build_generation_env(
    bind: Option<&str>,
    port: Option<u16>,
    locked_port: Option<u16>,
    allow_host: Option<&str>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    if let Some(b) = bind {
        set_env_var(&mut env, "MO_BIND", b.to_string());
    }
    if let Some(p) = locked_port.or(port) {
        set_env_var(&mut env, "MO_PORT", p.to_string());
    }
    if let Some(ah) = allow_host {
        set_env_var(&mut env, "MO_ALLOW_HOST", ah.to_string());
    }
    env
}

fn set_env_var(env: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some(slot) = env.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value;
    } else {
        env.push((key.to_string(), value));
    }
}

fn entry_root_dir(entry_file: Option<&[u8]>) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    if let Some(raw) = entry_file {
        let p = Path::new(std::ffi::OsStr::from_bytes(raw));
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            return parent.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn run_serve_hybrid(
    opts: &HybridServeOptions<'_>,
    output: &mut dyn Write,
    errors: &mut dyn Write,
) -> i32 {
    reset_signal();
    if let Err(e) = install_signal_handlers() {
        let _ = writeln!(
            errors,
            "error E1409: mo serve could not watch for stop signals: {e}"
        );
        return 1;
    }
    if let Err(reason) = refuse_legacy_actor_store(opts.data_dir) {
        let _ = writeln!(errors, "error E1409: {reason}");
        return 1;
    }
    match std::fs::metadata(opts.data_dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            let _ = writeln!(
                errors,
                "error E1409: mo serve can't use the data folder {}: Not a directory",
                opts.data_dir.display()
            );
            return 1;
        }
        Err(e) => {
            let _ = writeln!(
                errors,
                "error E1409: mo serve can't use the data folder {}: {e}",
                opts.data_dir.display()
            );
            return 1;
        }
    }

    let InitialBundle {
        candidate: candidate_bundle,
        bundle: initial_bundle,
        old_bundle,
        context: initial_context,
    } = match load_initial_bundle(opts, errors) {
        Ok(v) => v,
        Err(rc) => return rc,
    };

    let first_actor_name =
        inspect_bundle_actors(&initial_bundle).and_then(|(_, names)| names.into_iter().next());
    let mut sources = SourceMap::new();
    let mut diags = DiagBag::new();
    let Some(compiled) = compile_bundle_for(
        &initial_bundle,
        old_bundle.as_deref(),
        opts.migration,
        initial_context.as_deref(),
        opts.library,
        opts.build_digest,
        first_actor_name.as_deref(),
        &mut diags,
        &mut sources,
    ) else {
        let text = format_diags_to_string(&sources, &mut diags);
        let _ = write!(errors, "{text}");
        let _ = errors.flush();
        return 1;
    };

    let durable_actors = extract_durable_actors(&initial_bundle, compiled.image.file());
    if durable_actors.is_empty() {
        let _ = writeln!(
            errors,
            "error E1409: mo serve requires at least one durable actor"
        );
        return 1;
    }
    let store_pairs: Vec<(u32, String)> = durable_actors
        .iter()
        .map(|(idx, name, _)| (*idx, name.clone()))
        .collect();
    let resolved_stores = match resolve_durable_actor_stores(opts.data_dir, &store_pairs) {
        Ok(s) => s,
        Err(msg) => {
            let _ = writeln!(errors, "error E1409: {msg}");
            return 1;
        }
    };

    let multi_actor = resolved_stores.len() > 1;
    let mut single_admin_listener = if !multi_actor {
        match open_admin_listener(opts.admin_socket, errors) {
            Ok(l) => l,
            Err(rc) => return rc,
        }
    } else {
        None
    };

    let initial_gen =
        match extract_generation(&initial_bundle, compiled.wire, compiled.image.file()) {
            Ok(g) => g,
            Err(msg) => {
                let _ = writeln!(errors, "error E1409: {msg}");
                return 1;
            }
        };
    let coord = HybridCoordinator::new(
        initial_gen,
        opts.library.map(Path::to_path_buf),
        opts.build_digest,
    );

    let mut actor_hosts = Vec::with_capacity(resolved_stores.len());
    for (idx_pos, ((svc_idx, name, db_path), (_, _, module_name))) in
        resolved_stores.into_iter().zip(durable_actors).enumerate()
    {
        let Some(call_abi) = actor_call_abi(compiled.image.file(), svc_idx) else {
            let _ = writeln!(
                errors,
                "error E1409: could not inspect durable actor `{name}` interface"
            );
            return 1;
        };
        let is_primary = idx_pos == 0;
        let stop_flag = Arc::clone(&coord.actor_stopped);
        let drain_flag = Arc::clone(&coord.main_drain);
        let on_stop = Arc::new(move || {
            stop_flag.store(true, Ordering::Release);
            drain_flag.store(true, Ordering::Release);
        });
        let selector = (store_pairs.len() > 1).then(|| name.clone());
        let cfg = DurableActorStartConfig {
            bundle_spec: OwnedDurableBundleSpec {
                candidate: candidate_bundle.clone(),
                actor: selector.clone(),
                db_path,
                library: opts.library.map(Path::to_path_buf),
                upgrade: opts.upgrade,
                adopt: opts.adopt,
                migration: opts.migration.map(str::to_string),
                unconfined: opts.unconfined,
                limits: opts.limits,
                executable: opts.executable.clone(),
                build_digest: opts.build_digest,
                now_monotonic_us: 0,
            },
            actor_name: name,
            module_name,
            upgrade_actor_selector: selector,
            descriptor: svc_idx,
            actor_call_abi: call_abi,
            authorities: Vec::new(),
            admin_listener: if !multi_actor && is_primary {
                single_admin_listener.take()
            } else {
                None
            },
            upgrade_sync: Some(Arc::clone(&coord) as Arc<dyn UpgradeSync>),
            on_stop_wake: Some(on_stop),
        };
        match DurableActorHost::start(cfg, output, errors) {
            Ok(host) => actor_hosts.push(host),
            Err(rc) => {
                for h in &actor_hosts {
                    h.shutdown();
                }
                return rc;
            }
        }
    }
    coord.set_actor_hosts(actor_hosts.clone());
    let _multi_admin_mux = if multi_actor && let Some(sock_path) = opts.admin_socket {
        match start_multi_admin_mux(sock_path, actor_hosts.clone(), errors) {
            Ok(m) => Some(m),
            Err(rc) => {
                for h in &actor_hosts {
                    h.shutdown();
                }
                return rc;
            }
        }
    } else {
        None
    };

    let locked_port = Arc::new(Mutex::new(opts.port.filter(|&p| p != 0)));
    let listener_pool = Arc::new(HttpListenerPool::new());
    let announced = Arc::new(AtomicBool::new(false));
    let wrote_ready = Arc::new(AtomicBool::new(false));
    let ready_file_owned = opts.ready_file.map(Path::to_path_buf);
    let data_dir_owned = opts.data_dir.to_path_buf();
    let root_dir = entry_root_dir(opts.entry_file);

    let mut exit_code = 0i32;
    while let Some(generation) = coord.acquire_next_generation() {
        let cur_locked = *locked_port.lock().unwrap_or_else(PoisonError::into_inner);
        let env = build_generation_env(opts.bind, opts.port, cur_locked, opts.allow_host);
        let mut host = match HostContext::stdio_with_roots(
            Vec::new(),
            env,
            Some(&root_dir),
            Some(opts.data_dir),
        ) {
            Ok(h) => h,
            Err(msg) => {
                coord.finish_generation();
                let _ = writeln!(errors, "error E1409: {msg}");
                exit_code = 1;
                break;
            }
        };
        host.set_http_upgrade_control(Arc::clone(&listener_pool), Arc::clone(&coord.main_drain));
        let lp = Arc::clone(&locked_port);
        let ann = Arc::clone(&announced);
        let wr = Arc::clone(&wrote_ready);
        let rf = ready_file_owned.clone();
        let dd = data_dir_owned.clone();
        host.set_on_http_bind(Arc::new(move |bound_host, bound_port, is_tls| {
            {
                let mut guard = lp.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.is_none() {
                    *guard = Some(bound_port);
                }
            }
            let scheme = if is_tls { "https" } else { "http" };
            let url = format!("{scheme}://{bound_host}:{bound_port}");
            if let Some(ref ready_path) = rf
                && crate::write_ready_file(ready_path, &url, bound_port, &dd).is_ok()
            {
                wr.store(true, Ordering::Release);
            }
            if !ann.swap(true, Ordering::AcqRel) {
                println!("mo serve: listening on {url}");
            }
        }));

        let image = match load_generation_image(&generation.wire) {
            Ok(img) => img,
            Err(msg) => {
                coord.finish_generation();
                let _ = writeln!(errors, "error E1409: {msg}");
                exit_code = 70;
                break;
            }
        };
        let mut process = Process::new(&image, opts.limits, host);
        for actor in &actor_hosts {
            if let Some(&svc_idx) = generation.actors_by_name.get(actor.actor_name()) {
                process.set_external_actor(svc_idx, Arc::clone(actor) as Arc<dyn ActorBackend>);
            }
        }
        let stopped_ref = Arc::clone(&coord.actor_stopped);
        let outcome = process.call_main_controlled(
            generation.main_fn,
            Some(&mut || !stopped_ref.load(Ordering::Acquire) && !is_signalled()),
        );
        drop(process);
        coord.finish_generation();

        if is_signalled() || coord.actor_stopped.load(Ordering::Acquire) {
            break;
        }
        match outcome {
            ControlledOutcome::Cancelled => continue,
            ControlledOutcome::Returned(_) if coord.is_quiescing() => continue,
            ControlledOutcome::Returned(_) => break,
            ControlledOutcome::Failed(defect) | ControlledOutcome::Stopped(defect) => {
                let rendered = render_defect(image.file(), &defect);
                let _ = writeln!(errors, "mo serve: main failed:\n{rendered}");
                let _ = errors.flush();
                exit_code = 70;
                break;
            }
        }
    }
    listener_pool.clear();

    if wrote_ready.load(Ordering::Acquire)
        && let Some(ready_path) = opts.ready_file
    {
        crate::clear_ready_file(ready_path);
    }
    for actor in &actor_hosts {
        if exit_code == 0
            && let Some(rc) = actor.exit_code()
        {
            exit_code = rc;
        }
        actor.shutdown();
    }
    if exit_code == 0 && is_signalled() {
        let _ = writeln!(errors, "mo serve: stop: a signal asked the service to stop");
        let _ = errors.flush();
    }
    exit_code
}
