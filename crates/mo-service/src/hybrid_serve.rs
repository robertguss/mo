use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mo_base::{
    DiagBag, DisplayMetrics, RenderFormat, SourceMap, TerminalEncoding, render_diagnostic_default,
};
use mo_bytecode::{BytecodeFile, FunctionKind, load as load_bytecode};
use mo_def::limits::{
    MO_LIMIT_UPGRADE_DRAIN_MS, MO_LIMIT_UPGRADE_RESTART_HEAP, MO_LIMIT_UPGRADE_RESTART_WORK,
};
use mo_host::HostContext;
use mo_host::http_server::{BindRule, HttpListenerPool};
use mo_vm::{
    ActorBackend, CodeUpgradeHandle, ControlledOutcome, Image, Limits, PendingActivateHandle,
    PendingDrainHandle, Process, UpgradableMainConfig, code_upgrade_channel, is_actor_service,
    render_defect,
};

use crate::binary::sha256_bytes;
use crate::durable_actors::{DurableActorHost, DurableActorStartConfig, actor_call_abi};
use crate::listener::signals::{install_signal_handlers, is_signalled, reset_signal};
use crate::mcp::UpgradeSync;
use crate::serve::{MO_EXIT_STORE_BUSY, OwnedDurableBundleSpec};
use crate::store::StoreStatus;
use crate::store::history::{FolderStatus, read_store_identity_wait};
use crate::store_path::{
    discover_durable_actor_stores_wait, ensure_private_dir, inspect_bundle_actor_records,
    inspect_bundle_actors, list_probe_store_paths, refuse_legacy_actor_store,
    resolve_durable_actor_stores_wait, validate_actor_name,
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
    pub schedulers: Option<usize>,
    pub engine: mo_vm::Engine,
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

pub fn probe_data_dir_hybrid(data_dir: &Path, actor: Option<&str>) -> Result<bool, (i32, String)> {
    if actor.is_some() {
        return Ok(false);
    }
    if refuse_legacy_actor_store(data_dir).is_err() {
        return Ok(false);
    }
    if !std::fs::metadata(data_dir).is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    }
    let Ok(paths) = list_probe_store_paths(data_dir) else {
        return Ok(false);
    };
    let mut detected_hybrid = false;
    for path in paths {
        match read_store_identity_wait(&path, true) {
            Ok((_, Some(prog))) => {
                if inspect_bundle_actors(&prog.bundle)
                    .is_some_and(|(has_main, actors)| has_main && !actors.is_empty())
                {
                    detected_hybrid = true;
                }
            }
            Ok((_, None)) => {}
            Err(FolderStatus::Owned) => {
                return Err((
                    MO_EXIT_STORE_BUSY,
                    format!(
                        "mo serve: could not open saved state at {}: {}; stopped waiting",
                        path.display(),
                        StoreStatus::Busy.text().unwrap_or("store busy")
                    ),
                ));
            }
            Err(_) => {}
        }
    }
    Ok(detected_hybrid)
}

#[derive(Clone)]
struct Generation {
    wire: Vec<u8>,
    main_fn: u32,
    actors_by_name: HashMap<String, u32>,
    actor_records: Vec<(u32, String, String)>,
}

struct PendingUpgrade {
    prepared: mo_vm::PreparedUpgrade,
    generation: Generation,
    bundle: Vec<u8>,
    context: Vec<u8>,
    driving_actor: Option<String>,
    migration: Option<String>,
    staged_peers: Vec<Arc<DurableActorHost>>,
    new_hosts: Vec<(Arc<DurableActorHost>, PathBuf)>,
}

struct CoordinatorState {
    active: Generation,
    pending: Option<PendingUpgrade>,
    pending_drain: Option<PendingDrainHandle>,
    pending_activate: Option<PendingActivateHandle>,
    pending_active_generation: Option<Generation>,
    split_brain_error: Option<String>,
}

struct HybridRuntimeEnv {
    engine: mo_vm::Engine,
    data_dir: PathBuf,
    library: Option<PathBuf>,
    unconfined: bool,
    limits: Limits,
    executable: PathBuf,
    build_digest: [u8; 32],
}

struct HybridCoordinator {
    self_ref: Mutex<Weak<Self>>,
    state: Mutex<CoordinatorState>,
    upgrade_handle: CodeUpgradeHandle,
    listener_pool: Arc<HttpListenerPool>,
    main_drain: Arc<AtomicBool>,
    actor_stopped: Arc<AtomicBool>,
    runtime: HybridRuntimeEnv,
    actor_hosts: Mutex<Vec<Arc<DurableActorHost>>>,
}

impl HybridCoordinator {
    fn new(
        initial: Generation,
        runtime: HybridRuntimeEnv,
        upgrade_handle: CodeUpgradeHandle,
        listener_pool: Arc<HttpListenerPool>,
    ) -> Arc<Self> {
        let arc = Arc::new(Self {
            self_ref: Mutex::new(Weak::new()),
            state: Mutex::new(CoordinatorState {
                active: initial,
                pending: None,
                pending_drain: None,
                pending_activate: None,
                pending_active_generation: None,
                split_brain_error: None,
            }),
            upgrade_handle,
            listener_pool,
            main_drain: Arc::new(AtomicBool::new(false)),
            actor_stopped: Arc::new(AtomicBool::new(false)),
            runtime,
            actor_hosts: Mutex::new(Vec::new()),
        });
        *arc.self_ref.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&arc);
        arc
    }

    fn set_actor_hosts(&self, hosts: Vec<Arc<DurableActorHost>>) {
        let mut guard = self
            .actor_hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = hosts;
    }

    fn actor_hosts(&self) -> Vec<Arc<DurableActorHost>> {
        self.actor_hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn active_wire(&self) -> Vec<u8> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .wire
            .clone()
    }

    fn split_brain_error(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .split_brain_error
            .clone()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "spawning an actor host takes bundle, context, bytecode, service index, names, and shared native handle"
    )]
    fn spawn_new_actor_host(
        &self,
        bundle: &[u8],
        context: &[u8],
        bc_file: &BytecodeFile,
        svc_idx: u32,
        name: &str,
        module_name: &str,
        shared_native: Option<mo_vm::SharedNativeCode>,
    ) -> Result<(Arc<DurableActorHost>, PathBuf), String> {
        validate_actor_name(name)?;
        let actors_dir = self.runtime.data_dir.join("actors");
        ensure_private_dir(&actors_dir)?;
        let db_path = actors_dir.join(format!("{name}.sqlite"));
        let call_abi = actor_call_abi(bc_file, svc_idx)
            .ok_or_else(|| format!("could not inspect durable actor `{name}` interface"))?;
        let sync_arc = self
            .self_ref
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
            .map(|c| c as Arc<dyn UpgradeSync>);
        let stop_flag = Arc::clone(&self.actor_stopped);
        let drain_flag = Arc::clone(&self.main_drain);
        let on_stop = Arc::new(move || {
            stop_flag.store(true, Ordering::Release);
            drain_flag.store(true, Ordering::Release);
        });
        let cand_digest = sha256_bytes(bundle);
        let new_actor_ctx = (!context.is_empty()).then(|| {
            crate::binary::compile_context::read_compile_context(context)
                .and_then(|c| {
                    crate::binary::compile_context::write_compile_context("", &c.files, None)
                        .map(|(b, _)| b)
                })
                .unwrap_or_else(|| context.to_vec())
        });
        let cfg = DurableActorStartConfig {
            bundle_spec: OwnedDurableBundleSpec {
                engine: self.runtime.engine,
                shared_native,
                candidate: Some((bundle.to_vec(), cand_digest)),
                initial_context: new_actor_ctx,
                actor: Some(name.to_string()),
                db_path: db_path.clone(),
                library: self.runtime.library.clone(),
                upgrade: false,
                adopt: false,
                migration: None,
                unconfined: self.runtime.unconfined,
                limits: self.runtime.limits,
                executable: self.runtime.executable.clone(),
                build_digest: self.runtime.build_digest,
                now_monotonic_us: 0,
            },
            actor_name: name.to_string(),
            module_name: module_name.to_string(),
            upgrade_actor_selector: Some(name.to_string()),
            descriptor: svc_idx,
            actor_call_abi: call_abi,
            authorities: Vec::new(),
            admin_listener: None,
            upgrade_sync: sync_arc,
            on_stop_wake: Some(on_stop),
        };
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        match DurableActorHost::start(cfg, &mut out_buf, &mut err_buf) {
            Ok(host) => Ok((host, db_path)),
            Err(_) => {
                let detail = String::from_utf8_lossy(&err_buf).trim().to_string();
                Err(if detail.is_empty() {
                    format!("failed to start new durable actor `{name}`")
                } else {
                    detail
                })
            }
        }
    }
}

fn cleanup_aborted_pending(pending: PendingUpgrade) {
    for (host, db_path) in pending.new_hosts {
        host.shutdown();
        let _ = std::fs::remove_file(&db_path);
    }
    for peer in pending.staged_peers {
        peer.abort_staged_upgrade();
    }
}

impl UpgradeSync for HybridCoordinator {
    fn prepare(
        &self,
        bundle: &[u8],
        old_bundle: Option<&[u8]>,
        context: &[u8],
        actor: Option<&str>,
        migration: Option<&str>,
    ) -> Result<(), String> {
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let selected_actor = actor.map(str::to_string).or_else(|| {
            inspect_bundle_actors(bundle).and_then(|(_, names)| names.into_iter().next())
        });
        let existing_ctx = (!context.is_empty()).then_some(context);
        let compiled = compile_bundle_for(
            bundle,
            old_bundle,
            migration,
            existing_ctx,
            self.runtime.library.as_deref(),
            self.runtime.build_digest,
            selected_actor.as_deref(),
            &mut diags,
            &mut sources,
        )
        .ok_or_else(|| format_diags_to_string(&sources, &mut diags))?;
        let generation = extract_generation(bundle, compiled.wire, compiled.image.file())?;
        let prepared = mo_vm::PreparedUpgrade::compile(&generation.wire, self.runtime.engine)?;
        let hosts = self.actor_hosts();
        for host in &hosts {
            if !generation.actors_by_name.contains_key(host.actor_name()) {
                return Err(format!(
                    "candidate program removed durable actor `{}`",
                    host.actor_name()
                ));
            }
        }
        let prev = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.pending.replace(PendingUpgrade {
                prepared,
                generation,
                bundle: bundle.to_vec(),
                context: context.to_vec(),
                driving_actor: selected_actor,
                migration: migration.map(str::to_string),
                staged_peers: Vec::new(),
                new_hosts: Vec::new(),
            })
        };
        if let Some(old) = prev {
            cleanup_aborted_pending(old);
        }
        Ok(())
    }

    fn begin_quiesce(&self, force_purge: bool) -> Result<(), String> {
        let handle = self
            .upgrade_handle
            .start_drain_old(MO_LIMIT_UPGRADE_DRAIN_MS, force_purge)?;
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.pending_drain = Some(handle);
        Ok(())
    }

    fn poll_quiesce(&self) -> Option<Result<(), String>> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ref handle) = guard.pending_drain else {
            return Some(Ok(()));
        };
        match handle.try_poll() {
            None => None,
            Some(Ok(_)) => {
                guard.pending_drain = None;
                Some(Ok(()))
            }
            Some(Err(msg)) => {
                guard.pending_drain = None;
                Some(Err(msg))
            }
        }
    }

    fn pending_shared_native(&self) -> Option<mo_vm::SharedNativeCode> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .pending
            .as_ref()
            .map(|p| p.prepared.shared_native_code())
    }

    fn prepare_activation(&self) -> Result<(), String> {
        let (bundle, context, driving_actor, migration, generation, shared_native) = {
            let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(ref p) = guard.pending else {
                return Err("no staged candidate generation".to_string());
            };
            (
                p.bundle.clone(),
                p.context.clone(),
                p.driving_actor.clone(),
                p.migration.clone(),
                p.generation.clone(),
                p.prepared.shared_native_code(),
            )
        };

        let existing_hosts = self.actor_hosts();
        let mut staged_peers: Vec<Arc<DurableActorHost>> = Vec::new();
        for host in &existing_hosts {
            let is_driver = driving_actor
                .as_deref()
                .is_some_and(|sel| host.matches_selector(sel));
            if is_driver {
                continue;
            }
            if let Err(err) = host.stage_peer_upgrade(
                bundle.clone(),
                context.clone(),
                migration.clone(),
                self.runtime.library.clone(),
                self.runtime.build_digest,
                Some(shared_native.clone()),
            ) {
                for peer in staged_peers {
                    peer.abort_staged_upgrade();
                }
                return Err(err);
            }
            staged_peers.push(Arc::clone(host));
        }

        let bc_file = load_bytecode(&generation.wire)
            .map_err(|e| format!("bytecode failed verification: {e}"))?;
        let mut new_hosts: Vec<(Arc<DurableActorHost>, PathBuf)> = Vec::new();
        for (svc_idx, name, module_name) in &generation.actor_records {
            if existing_hosts.iter().any(|h| h.actor_name() == name) {
                continue;
            }
            match self.spawn_new_actor_host(
                &bundle,
                &context,
                &bc_file,
                *svc_idx,
                name,
                module_name,
                Some(shared_native.clone()),
            ) {
                Ok(pair) => new_hosts.push(pair),
                Err(err) => {
                    for (h, p) in new_hosts {
                        h.shutdown();
                        let _ = std::fs::remove_file(&p);
                    }
                    for peer in staged_peers {
                        peer.abort_staged_upgrade();
                    }
                    return Err(err);
                }
            }
        }

        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ref mut p) = guard.pending else {
            for (h, p_db) in new_hosts {
                h.shutdown();
                let _ = std::fs::remove_file(&p_db);
            }
            for peer in staged_peers {
                peer.abort_staged_upgrade();
            }
            return Err("staged candidate generation disappeared".to_string());
        };
        p.staged_peers = staged_peers;
        p.new_hosts = new_hosts;
        Ok(())
    }

    fn commit(&self) -> Result<(), String> {
        let pending = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.pending_drain = None;
            guard.pending.take()
        };
        let Some(next_up) = pending else {
            return Err("no staged candidate generation to commit".to_string());
        };
        for (idx, peer) in next_up.staged_peers.iter().enumerate() {
            if let Err(err) = peer.commit_staged_upgrade() {
                for remaining in &next_up.staged_peers[idx + 1..] {
                    remaining.abort_staged_upgrade();
                }
                for (host, db_path) in next_up.new_hosts {
                    host.shutdown();
                    let _ = std::fs::remove_file(&db_path);
                }
                let msg = format!(
                    "multi-actor upgrade commit failed on durable actor `{}` ({err}); shutting down fail-closed to prevent split-brain; re-run `mo serve <source> --data {} --upgrade` to converge all actor stores",
                    peer.actor_name(),
                    self.runtime.data_dir.display()
                );
                let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.split_brain_error = Some(msg.clone());
                return Err(msg);
            }
        }
        let external_actors: HashMap<u32, Arc<dyn ActorBackend>> = {
            let hosts = self
                .actor_hosts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut map = HashMap::new();
            for host in hosts.iter() {
                if let Some(&idx) = next_up.generation.actors_by_name.get(host.actor_name()) {
                    map.insert(idx, Arc::clone(host) as Arc<dyn ActorBackend>);
                }
            }
            for (host, _) in &next_up.new_hosts {
                if let Some(&idx) = next_up.generation.actors_by_name.get(host.actor_name()) {
                    map.insert(idx, Arc::clone(host) as Arc<dyn ActorBackend>);
                }
            }
            map
        };
        self.listener_pool.begin_generation();
        let pending_activate = match self.upgrade_handle.start_prepared(
            next_up.prepared,
            next_up.generation.main_fn,
            next_up.generation.actors_by_name.clone(),
            external_actors,
        ) {
            Ok(handle) => handle,
            Err(err) => {
                for (host, db_path) in next_up.new_hosts {
                    host.shutdown();
                    let _ = std::fs::remove_file(&db_path);
                }
                let msg = format!(
                    "multi-actor upgrade scheduler activation failed ({err}); shutting down fail-closed to prevent split-brain; re-run `mo serve <source> --data {} --upgrade` to converge",
                    self.runtime.data_dir.display()
                );
                let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.split_brain_error = Some(msg.clone());
                return Err(msg);
            }
        };
        {
            let mut hosts = self
                .actor_hosts
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (host, _) in next_up.new_hosts {
                hosts.push(host);
            }
            for host in hosts.iter() {
                if let Some(&idx) = next_up.generation.actors_by_name.get(host.actor_name()) {
                    host.set_descriptor(idx);
                }
            }
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.pending_active_generation = Some(next_up.generation);
        guard.pending_activate = Some(pending_activate);
        Ok(())
    }

    fn poll_commit(&self) -> Option<Result<(), String>> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ref handle) = guard.pending_activate else {
            return Some(Ok(()));
        };
        let res = handle.try_poll()?;
        guard.pending_activate = None;
        match res {
            Ok(_) => {
                if let Some(generation) = guard.pending_active_generation.take() {
                    guard.active = generation;
                }
                Some(Ok(()))
            }
            Err(err) => {
                guard.pending_active_generation = None;
                let msg = format!(
                    "new code generation failed to activate ({err}); shutting down fail-closed to prevent split-brain; re-run `mo serve <source> --data {} --upgrade` to converge",
                    self.runtime.data_dir.display()
                );
                guard.split_brain_error = Some(msg.clone());
                Some(Err(msg))
            }
        }
    }

    fn record_fail_closed(&self, reason: &str) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.pending_active_generation = None;
        guard.pending_activate = None;
        if guard.split_brain_error.is_none() {
            guard.split_brain_error = Some(reason.to_string());
        }
    }

    fn abort(&self) {
        let pending = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.pending_drain = None;
            guard.pending.take()
        };
        if let Some(old) = pending {
            cleanup_aborted_pending(old);
        }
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
        if !is_actor_service(file, idx) {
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
    let actor_records = extract_durable_actors(bundle, file);
    let mut actors_by_name = HashMap::new();
    for (idx, name, _) in &actor_records {
        actors_by_name.insert(name.clone(), *idx);
    }
    Ok(Generation {
        wire,
        main_fn,
        actors_by_name,
        actor_records,
    })
}

fn load_generation_image(wire: &[u8], engine: mo_vm::Engine) -> Result<Image, String> {
    let bc = load_bytecode(wire).map_err(|e| format!("bytecode failed verification: {e}"))?;
    let init_limits = Limits {
        heap_size: MO_LIMIT_UPGRADE_RESTART_HEAP as usize,
        ..Limits::default()
    };
    let mut image =
        Image::init_bounded(bc, init_limits, MO_LIMIT_UPGRADE_RESTART_WORK).map_err(|b| {
            let raw = mo_vm::render_defect_raw(&b.0, &b.1);
            format!("bug: {raw}")
        })?;
    image.set_engine(engine).map_err(|e| e.to_string())?;
    Ok(image)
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
        match discover_durable_actor_stores_wait(opts.data_dir) {
            Ok(stores) => {
                let mut fallback_old_bundle = None;
                for (_, store_path) in &stores {
                    match read_store_identity_wait(store_path, true) {
                        Ok((_, Some(prog))) => {
                            if opts.upgrade && opts.migration.is_some() {
                                if prog.source != digest && old_bundle.is_none() {
                                    old_bundle = Some(prog.bundle.clone());
                                }
                                if fallback_old_bundle.is_none() {
                                    fallback_old_bundle = Some(prog.bundle);
                                }
                            }
                            if context.is_none() && !prog.context.is_empty() {
                                context = Some(prog.context);
                            }
                        }
                        Ok((_, None)) => {}
                        Err(FolderStatus::Owned) => {
                            let _ = writeln!(
                                errors,
                                "mo serve: could not open saved state at {}: {}; stopped waiting",
                                store_path.display(),
                                StoreStatus::Busy.text().unwrap_or("store busy")
                            );
                            let _ = errors.flush();
                            return Err(MO_EXIT_STORE_BUSY);
                        }
                        Err(_) => {}
                    }
                }
                if old_bundle.is_none() {
                    old_bundle = fallback_old_bundle;
                }
            }
            Err((rc, msg)) => {
                let _ = writeln!(errors, "{msg}");
                let _ = errors.flush();
                return Err(rc);
            }
        }
        return Ok(InitialBundle {
            candidate: Some((bundle.clone(), digest)),
            bundle,
            old_bundle,
            context,
        });
    }
    let stores = match discover_durable_actor_stores_wait(opts.data_dir) {
        Ok(s) => s,
        Err((rc, msg)) => {
            let _ = writeln!(errors, "{msg}");
            let _ = errors.flush();
            return Err(rc);
        }
    };
    if stores.is_empty() {
        let _ = writeln!(
            errors,
            "mo serve: {} has no recorded program; provide a source file",
            opts.data_dir.display()
        );
        return Err(1);
    }
    let mut reference: Option<(String, crate::store::programs::StoredProgram)> = None;
    for (actor_name, store_path) in &stores {
        let prog = match read_store_identity_wait(store_path, true) {
            Ok((_, Some(prog))) => prog,
            Ok((_, None)) => {
                let _ = writeln!(
                    errors,
                    "mo serve: {} has no recorded program; provide a source file",
                    store_path.display()
                );
                let _ = errors.flush();
                return Err(1);
            }
            Err(FolderStatus::Owned) => {
                let _ = writeln!(
                    errors,
                    "mo serve: could not open saved state at {}: {}; stopped waiting",
                    store_path.display(),
                    StoreStatus::Busy.text().unwrap_or("store busy")
                );
                let _ = errors.flush();
                return Err(MO_EXIT_STORE_BUSY);
            }
            Err(err) => {
                let _ = writeln!(
                    errors,
                    "mo serve: could not read {}: {err:?}",
                    store_path.display()
                );
                let _ = errors.flush();
                return Err(1);
            }
        };
        let label = actor_name
            .clone()
            .unwrap_or_else(|| store_path.display().to_string());
        if let Some((ref first_name, ref first_prog)) = reference {
            if prog.source != first_prog.source || prog.bundle != first_prog.bundle {
                let _ = writeln!(
                    errors,
                    "mo serve: durable actor stores in {} are on divergent program generations (`{first_name}` ordinal {} vs `{label}` ordinal {}); refusing folder-only startup; run `mo serve <source> --data {} --upgrade` to converge all actor stores",
                    opts.data_dir.display(),
                    first_prog.ordinal,
                    prog.ordinal,
                    opts.data_dir.display()
                );
                let _ = errors.flush();
                return Err(1);
            }
        } else {
            reference = Some((label, prog));
        }
    }
    let (_, first_prog) = reference.ok_or(1)?;
    Ok(InitialBundle {
        candidate: None,
        bundle: first_prog.bundle,
        old_bundle: None,
        context: (!first_prog.context.is_empty()).then_some(first_prog.context),
    })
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

fn request_body_str(req: &[u8]) -> Option<&str> {
    let head_end = req.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    std::str::from_utf8(&req[head_end..]).ok()
}

fn extract_migration_module(body: &str) -> Option<&str> {
    let key = "\"migration\":\"";
    let start = body.find(key)? + key.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    let full = &rest[..end];
    full.rsplit_once('.').map(|(m, _)| m)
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

fn select_admin_target<'a>(
    req: &[u8],
    hosts: &'a [Arc<DurableActorHost>],
    pinned_upgrade: &mut Option<String>,
) -> Option<&'a Arc<DurableActorHost>> {
    if let Some(sel) = header_actor_selector(req) {
        return hosts.iter().find(|h| h.matches_selector(&sel));
    }
    if hosts.len() == 1 {
        return hosts.first();
    }
    let body = request_body_str(req)?;
    if body.contains("\"name\":\"mo-overview\"") {
        return hosts.first();
    }
    if body.contains("\"name\":\"mo-upgrade-open\"") {
        let chosen = extract_migration_module(body)
            .and_then(|m| hosts.iter().find(|h| h.matches_selector(m)))
            .or_else(|| hosts.first());
        *pinned_upgrade = chosen.map(|h| h.actor_name().to_string());
        return chosen;
    }
    if body.contains("\"name\":\"mo-upgrade-page\"")
        || body.contains("\"name\":\"mo-upgrade-commit\"")
    {
        if let Some(ref pinned) = *pinned_upgrade
            && let Some(found) = hosts.iter().find(|h| h.actor_name() == pinned)
        {
            return Some(found);
        }
        return hosts.first();
    }
    None
}

fn start_multi_admin_mux(
    sock_path: &Path,
    coord: Arc<HybridCoordinator>,
    errors: &mut dyn Write,
) -> Result<MultiAdminMux, i32> {
    let listener = match crate::listener::bind_unix_socket(sock_path) {
        Ok(l) => l,
        Err(status) => {
            let _ = writeln!(
                errors,
                "error E1409: mo serve could not open admin socket at {}: {}",
                sock_path.display(),
                status.text().unwrap_or("listener I/O failed")
            );
            return Err(1);
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let mut pinned_upgrade: Option<String> = None;
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    let Ok(req) = read_admin_http_request(&mut client) else {
                        continue;
                    };
                    let hosts = coord.actor_hosts();
                    let target = select_admin_target(&req, &hosts, &mut pinned_upgrade);
                    let Some(host) = target else {
                        let names: Vec<&str> = hosts.iter().map(|h| h.actor_name()).collect();
                        let msg = if let Some(sel) = header_actor_selector(&req) {
                            format!(
                                "durable actor `{sel}` was not found (available: {})",
                                names.join(", ")
                            )
                        } else {
                            format!(
                                "multiple durable actors exist ({}); pass --actor NAME",
                                names.join(", ")
                            )
                        };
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
    let resolved_stores = match resolve_durable_actor_stores_wait(opts.data_dir, &store_pairs) {
        Ok(s) => s,
        Err((rc, msg)) => {
            let _ = writeln!(errors, "{msg}");
            let _ = errors.flush();
            return rc;
        }
    };

    let (upgrade_handle, upgrade_rx) = code_upgrade_channel();
    let listener_pool = Arc::new(HttpListenerPool::new());
    let initial_gen =
        match extract_generation(&initial_bundle, compiled.wire, compiled.image.file()) {
            Ok(g) => g,
            Err(msg) => {
                let _ = writeln!(errors, "error E1409: {msg}");
                return 1;
            }
        };
    let coord = HybridCoordinator::new(
        initial_gen.clone(),
        HybridRuntimeEnv {
            engine: opts.engine,
            data_dir: opts.data_dir.to_path_buf(),
            library: opts.library.map(Path::to_path_buf),
            unconfined: opts.unconfined,
            limits: opts.limits,
            executable: opts.executable.clone(),
            build_digest: opts.build_digest,
        },
        upgrade_handle,
        Arc::clone(&listener_pool),
    );

    let scheduler_image = match load_generation_image(&initial_gen.wire, opts.engine) {
        Ok(img) => img,
        Err(msg) => {
            let _ = writeln!(errors, "error E1409: {msg}");
            return 70;
        }
    };
    let shared_native = scheduler_image.shared_native_code();

    let mut initial_hosts = Vec::with_capacity(resolved_stores.len());
    for ((svc_idx, name, db_path), (_, _, module_name)) in
        resolved_stores.into_iter().zip(durable_actors)
    {
        let Some(call_abi) = actor_call_abi(compiled.image.file(), svc_idx) else {
            let _ = writeln!(
                errors,
                "error E1409: could not inspect durable actor `{name}` interface"
            );
            return 1;
        };
        let stop_flag = Arc::clone(&coord.actor_stopped);
        let drain_flag = Arc::clone(&coord.main_drain);
        let on_stop = Arc::new(move || {
            stop_flag.store(true, Ordering::Release);
            drain_flag.store(true, Ordering::Release);
        });
        let selector = Some(name.clone());
        let actor_mig = opts.migration.filter(|m| {
            store_pairs.len() == 1
                || m.rsplit_once('.')
                    .is_some_and(|(mod_part, _)| mod_part == module_name || mod_part == name)
        });
        let cfg = DurableActorStartConfig {
            bundle_spec: OwnedDurableBundleSpec {
                engine: opts.engine,
                shared_native: Some(shared_native.clone()),
                candidate: candidate_bundle.clone(),
                initial_context: initial_context.clone(),
                actor: selector.clone(),
                db_path,
                library: opts.library.map(Path::to_path_buf),
                upgrade: opts.upgrade,
                adopt: opts.adopt,
                migration: actor_mig.map(str::to_string),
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
            admin_listener: None,
            upgrade_sync: Some(Arc::clone(&coord) as Arc<dyn UpgradeSync>),
            on_stop_wake: Some(on_stop),
        };
        match DurableActorHost::start(cfg, output, errors) {
            Ok(host) => initial_hosts.push(host),
            Err(rc) => {
                for h in &initial_hosts {
                    h.shutdown();
                }
                return rc;
            }
        }
    }
    drop(shared_native);
    coord.set_actor_hosts(initial_hosts);

    let _multi_admin_mux = if let Some(sock_path) = opts.admin_socket {
        match start_multi_admin_mux(sock_path, Arc::clone(&coord), errors) {
            Ok(m) => Some(m),
            Err(rc) => {
                for h in coord.actor_hosts() {
                    h.shutdown();
                }
                return rc;
            }
        }
    } else {
        None
    };

    let locked_port = Arc::new(Mutex::new(opts.port.filter(|&p| p != 0)));
    let announced = Arc::new(AtomicBool::new(false));
    let wrote_ready = Arc::new(AtomicBool::new(false));
    let ready_file_owned = opts.ready_file.map(Path::to_path_buf);
    let data_dir_owned = opts.data_dir.to_path_buf();

    let mut exit_code = 0i32;
    let cur_locked = *locked_port.lock().unwrap_or_else(PoisonError::into_inner);
    let env = build_generation_env(opts.bind, opts.port, cur_locked, opts.allow_host);
    match HostContext::stdio_with_roots(Vec::new(), env, Some(opts.data_dir), Some(opts.data_dir)) {
        Err(msg) => {
            let _ = writeln!(errors, "error E1409: {msg}");
            exit_code = 1;
        }
        Ok(mut host) => {
            host.set_protect_service_stores(true);
            if let Some(bind_host) = opts.bind {
                let mut rules = Vec::new();
                match cur_locked.or(opts.port) {
                    Some(0) => rules.push(BindRule {
                        host: bind_host.to_string(),
                        port: 0,
                        any_port: true,
                    }),
                    Some(p) => {
                        rules.push(BindRule {
                            host: bind_host.to_string(),
                            port: p,
                            any_port: false,
                        });
                        if opts.port == Some(0) {
                            rules.push(BindRule {
                                host: bind_host.to_string(),
                                port: 0,
                                any_port: false,
                            });
                        }
                    }
                    None => rules.push(BindRule {
                        host: bind_host.to_string(),
                        port: 0,
                        any_port: true,
                    }),
                }
                host.set_http_allowed_binds(rules);
            }
            host.set_http_upgrade_control(
                Arc::clone(&listener_pool),
                Arc::clone(&coord.main_drain),
            );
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

            let image = scheduler_image;
            {
                let mut external_actors: HashMap<u32, Arc<dyn ActorBackend>> = HashMap::new();
                for actor in coord.actor_hosts() {
                    if let Some(&svc_idx) = initial_gen.actors_by_name.get(actor.actor_name()) {
                        external_actors.insert(svc_idx, actor as Arc<dyn ActorBackend>);
                    }
                }
                let stopped_ref = Arc::clone(&coord.actor_stopped);
                let outcome = Process::run_main_upgradable(
                    UpgradableMainConfig {
                        image,
                        main_fn: initial_gen.main_fn,
                        actors_by_name: initial_gen.actors_by_name,
                        external_actors,
                        limits: opts.limits,
                        scheduler_workers: opts
                            .schedulers
                            .unwrap_or_else(mo_vm::default_scheduler_workers),
                        actor_call_timeout: None,
                    },
                    &mut host,
                    upgrade_rx,
                    Some(&mut || !stopped_ref.load(Ordering::Acquire) && !is_signalled()),
                );
                if !is_signalled() && !coord.actor_stopped.load(Ordering::Acquire) {
                    match outcome {
                        ControlledOutcome::Cancelled | ControlledOutcome::Returned(_) => {}
                        ControlledOutcome::Failed(defect) | ControlledOutcome::Stopped(defect) => {
                            let wire = coord.active_wire();
                            let rendered = load_bytecode(&wire)
                                .map(|bc| render_defect(&bc, &defect))
                                .unwrap_or_else(|_| defect.reason.clone());
                            let _ = writeln!(errors, "mo serve: main failed:\n{rendered}");
                            let _ = errors.flush();
                            exit_code = 70;
                        }
                    }
                }
            }
        }
    }
    listener_pool.clear();

    if wrote_ready.load(Ordering::Acquire)
        && let Some(ready_path) = opts.ready_file
    {
        crate::clear_ready_file(ready_path);
    }
    for actor in coord.actor_hosts() {
        if exit_code == 0
            && let Some(rc) = actor.exit_code()
        {
            exit_code = rc;
        }
        actor.shutdown();
    }
    if let Some(err) = coord.split_brain_error() {
        let _ = writeln!(errors, "mo serve: stop: {err}");
        let _ = errors.flush();
        exit_code = 70;
    }
    if exit_code == 0 && is_signalled() {
        let _ = writeln!(errors, "mo serve: stop: a signal asked the service to stop");
        let _ = errors.flush();
    }
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary::bundle::{BundleFile, write_bundle};

    const ALPHA_SRC: &str = r##"module AlphaMod
expose Alpha

durable actor Alpha
  state Int = 1
  calls val_a
end

fn val_a(s: Int, _t: Time) : Text
  "#{s}"
end
"##;

    const BETA_SRC: &str = r##"module BetaMod
expose Beta

durable actor Beta
  state Int = 10
  calls val_b
end

fn val_b(s: Int, _t: Time) : Text
  "#{s}"
end
"##;

    const TWO_ACTOR_MAIN_V1: &str = r##"module Main
use AlphaMod
use BetaMod

fn main(alpha: AlphaMod.Alpha, beta: BetaMod.Beta, console: Console)
  console.print("v1:#{alpha.val_a}:#{beta.val_b}")
end
"##;

    const TWO_ACTOR_MAIN_V2: &str = r##"module Main
use AlphaMod
use BetaMod

fn main(alpha: AlphaMod.Alpha, beta: BetaMod.Beta, console: Console)
  console.print("v2:#{alpha.val_a}:#{beta.val_b}")
end
"##;

    fn make_two_actor_bundle(main_src: &str) -> (Vec<u8>, [u8; 32]) {
        write_bundle(
            "main.mo",
            &[
                BundleFile {
                    path: "alpha-mod.mo".to_string(),
                    content: ALPHA_SRC.as_bytes().to_vec(),
                },
                BundleFile {
                    path: "beta-mod.mo".to_string(),
                    content: BETA_SRC.as_bytes().to_vec(),
                },
                BundleFile {
                    path: "main.mo".to_string(),
                    content: main_src.as_bytes().to_vec(),
                },
            ],
        )
        .expect("bundle write")
    }

    fn setup_two_actor_coordinator(
        tag: &str,
        engine: mo_vm::Engine,
    ) -> (
        PathBuf,
        Arc<HybridCoordinator>,
        mo_vm::CodeUpgradeReceiver,
        Vec<u8>,
        Vec<u8>,
        usize,
    ) {
        let dir =
            std::env::temp_dir().join(format!("mo-hybrid-coord-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("actors")).expect("mkdir actors");

        let (v1_bundle, v1_digest) = make_two_actor_bundle(TWO_ACTOR_MAIN_V1);
        let (v2_bundle, _) = make_two_actor_bundle(TWO_ACTOR_MAIN_V2);
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let compiled = compile_bundle_for(
            &v1_bundle,
            None,
            None,
            None,
            None,
            [0u8; 32],
            Some("Alpha"),
            &mut diags,
            &mut sources,
        )
        .expect("compile v1");
        let v1_wire = compiled.wire.clone();
        let initial_gen = extract_generation(&v1_bundle, compiled.wire, compiled.image.file())
            .expect("initial generation");
        let actors = extract_durable_actors(&v1_bundle, compiled.image.file());
        assert_eq!(actors.len(), 2);

        let sched_v1 = load_generation_image(&v1_wire, engine).expect("sched v1");
        let shared_v1 = sched_v1.shared_native_code();
        let v1_ptr = shared_v1.ptr_id();

        let (upgrade_handle, upgrade_rx) = code_upgrade_channel();
        let listener_pool = Arc::new(HttpListenerPool::new());
        let coord = HybridCoordinator::new(
            initial_gen,
            HybridRuntimeEnv {
                engine,
                data_dir: dir.clone(),
                library: None,
                unconfined: true,
                limits: Limits::default(),
                executable: PathBuf::from("/bin/false"),
                build_digest: [0u8; 32],
            },
            upgrade_handle,
            listener_pool,
        );

        let mut hosts = Vec::new();
        for (svc_idx, name, module_name) in actors {
            let call_abi = actor_call_abi(compiled.image.file(), svc_idx).expect("abi");
            let db_path = dir.join("actors").join(format!("{name}.sqlite"));
            let cfg = DurableActorStartConfig {
                bundle_spec: OwnedDurableBundleSpec {
                    engine,
                    shared_native: Some(shared_v1.clone()),
                    candidate: Some((v1_bundle.clone(), v1_digest)),
                    initial_context: None,
                    actor: Some(name.clone()),
                    db_path,
                    library: None,
                    upgrade: false,
                    adopt: false,
                    migration: None,
                    unconfined: true,
                    limits: Limits::default(),
                    executable: PathBuf::from("/bin/false"),
                    build_digest: [0u8; 32],
                    now_monotonic_us: 0,
                },
                actor_name: name.clone(),
                module_name,
                upgrade_actor_selector: Some(name),
                descriptor: svc_idx,
                actor_call_abi: call_abi,
                authorities: Vec::new(),
                admin_listener: None,
                upgrade_sync: Some(Arc::clone(&coord) as Arc<dyn UpgradeSync>),
                on_stop_wake: None,
            };
            let mut out = Vec::new();
            let mut err = Vec::new();
            let host = DurableActorHost::start(cfg, &mut out, &mut err).expect("start actor");
            hosts.push(host);
        }
        coord.set_actor_hosts(hosts);
        (dir, coord, upgrade_rx, v1_wire, v2_bundle, v1_ptr)
    }

    #[test]
    fn peer_commit_failure_records_split_brain_and_does_not_promote_active() {
        let (dir, coord, _upgrade_rx, v1_wire, v2_bundle, _) =
            setup_two_actor_coordinator("peer-fail", mo_vm::Engine::Vm);
        coord
            .prepare(&v2_bundle, None, &[], Some("Alpha"), None)
            .expect("prepare v2");
        coord.prepare_activation().expect("stage peer Beta");

        let beta = coord
            .actor_hosts()
            .into_iter()
            .find(|h| h.actor_name() == "Beta")
            .expect("Beta host");
        beta.shutdown();

        let err = coord
            .commit()
            .expect_err("peer commit failure must return Err instead of silent split-brain");
        assert!(
            err.contains("Beta") && err.contains("--upgrade"),
            "unexpected error: {err}"
        );
        assert!(coord.split_brain_error().is_some());
        assert_eq!(coord.active_wire(), v1_wire);

        for host in coord.actor_hosts() {
            host.shutdown();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scheduler_activation_failure_records_split_brain_and_does_not_promote_active() {
        let (dir, coord, upgrade_rx, v1_wire, v2_bundle, _) =
            setup_two_actor_coordinator("sched-fail", mo_vm::Engine::Vm);
        coord
            .prepare(&v2_bundle, None, &[], Some("Alpha"), None)
            .expect("prepare v2");
        coord.prepare_activation().expect("stage peer Beta");
        drop(upgrade_rx);

        let err = coord
            .commit()
            .expect_err("scheduler activation failure must return Err");
        assert!(
            err.contains("scheduler activation failed") && err.contains("--upgrade"),
            "unexpected error: {err}"
        );
        assert!(coord.split_brain_error().is_some());
        assert_eq!(coord.active_wire(), v1_wire);

        for host in coord.actor_hosts() {
            host.shutdown();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_startup_and_push_share_single_native_code_across_scheduler_and_actors() {
        if !mo_vm::Engine::Jit.is_available() {
            return;
        }
        let (dir, coord, upgrade_rx, v1_wire, v2_bundle, v1_ptr) =
            setup_two_actor_coordinator("shared-native", mo_vm::Engine::Jit);
        assert_ne!(v1_ptr, 0);
        for host in coord.actor_hosts() {
            assert_eq!(host.native_ptr_id(), v1_ptr);
        }

        coord
            .prepare(&v2_bundle, None, &[], Some("Alpha"), None)
            .expect("prepare v2");
        let v2_shared = coord
            .pending_shared_native()
            .expect("pending shared native");
        let v2_ptr = v2_shared.ptr_id();
        assert_ne!(v2_ptr, 0);
        assert_ne!(v2_ptr, v1_ptr);

        let mut mismatch_img = load_generation_image(&v1_wire, mo_vm::Engine::Jit).expect("v1 img");
        assert!(!mismatch_img.attach_shared_native(&v2_shared));

        coord.prepare_activation().expect("stage peer Beta");
        let beta = coord
            .actor_hosts()
            .into_iter()
            .find(|h| h.actor_name() == "Beta")
            .expect("Beta host");
        beta.commit_staged_upgrade().expect("commit Beta");
        assert_eq!(beta.native_ptr_id(), v2_ptr);

        drop(upgrade_rx);
        for host in coord.actor_hosts() {
            host.shutdown();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
