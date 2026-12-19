use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mo_base::{
    DiagBag, DisplayMetrics, RenderFormat, SourceMap, TerminalEncoding, render_diagnostic_default,
};
use mo_bytecode::{BytecodeFile, FunctionKind, load as load_bytecode};
use mo_def::Capability;
use mo_def::limits::{
    MO_LIMIT_MCP_BODY_BYTES, MO_LIMIT_MCP_BODY_US, MO_LIMIT_MCP_CONNECTIONS,
    MO_LIMIT_MCP_ENVELOPE_NODES, MO_LIMIT_MCP_HEADER_BYTES, MO_LIMIT_MCP_HEADER_US,
    MO_LIMIT_MCP_RESPONSE_BYTES, MO_LIMIT_MCP_WRITE_US, MO_LIMIT_UPGRADE_DRAIN_MS,
    MO_LIMIT_UPGRADE_RESTART_HEAP, MO_LIMIT_UPGRADE_RESTART_WORK,
};
use mo_host::HostContext;
use mo_host::http_server::{BindRule, HttpListenerPool};
use mo_vm::{
    ActorBackend, CodeUpgradeHandle, ControlledOutcome, Image, Limits, PendingActivateHandle,
    PendingDrainHandle, Process, UpgradableMainConfig, code_upgrade_channel, is_actor_service,
    render_defect,
};

use crate::binary::sha256_bytes;
use crate::durable_actors::{
    DurableActorHost, DurableActorStartConfig, actor_call_abi, actor_tool_abi_map,
};
use crate::json::{JsonValue, parse_json_strict};
use crate::listener::signals::{install_signal_handlers, is_signalled, reset_signal};
use crate::mcp::UpgradeSync;
use crate::mcp::http::{
    BodyBounds, BodyDecoder, BodyPlan, HeaderLimits, HeaderProblem, body_plan, find_header_end,
    http_response, parse_headers, stream_plan,
};
use crate::mcp::jsonrpc::{body_marks, rpc_error};
use crate::serve::{MO_EXIT_STORE_BUSY, OwnedDurableBundleSpec};
use crate::store::StoreStatus;
use crate::store::history::{FolderStatus, read_store_identity_wait};
use crate::store_path::{
    discover_durable_actor_stores_wait, ensure_private_dir, inspect_bundle_actor_records,
    inspect_bundle_actors, list_probe_store_paths, refuse_legacy_actor_store,
    resolve_durable_actor_stores_wait, validate_actor_name,
};
use crate::upgrade::bundle::{bundle_from_path, bundle_from_path_opts, compile_bundle_for};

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
    actor_contexts: HashMap<String, Vec<u8>>,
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
        reason = "spawning an actor host takes bundle, precompiled wire/context, bytecode, service index, names, and shared native handle"
    )]
    fn spawn_new_actor_host(
        &self,
        bundle: &[u8],
        wire: &[u8],
        actor_ctx: &[u8],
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
        let cfg = DurableActorStartConfig {
            bundle_spec: OwnedDurableBundleSpec {
                engine: self.runtime.engine,
                shared_native,
                precompiled: Some((wire.to_vec(), actor_ctx.to_vec())),
                candidate: Some((bundle.to_vec(), cand_digest)),
                initial_context: Some(actor_ctx.to_vec()),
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
                remove_sqlite_store_files(&db_path);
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

fn remove_sqlite_store_files(db_path: &Path) {
    let _ = std::fs::remove_file(db_path);
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut sidecar = OsString::from(db_path.as_os_str());
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

fn cleanup_aborted_pending(pending: PendingUpgrade) {
    for (host, db_path) in pending.new_hosts {
        host.shutdown();
        remove_sqlite_store_files(&db_path);
    }
    for peer in pending.staged_peers {
        peer.abort_staged_upgrade();
    }
}

fn check_live_actor_abi_compatibility(
    active: &Generation,
    candidate: &Generation,
    cand_bc: &BytecodeFile,
) -> Result<(), String> {
    let active_bc = mo_bytecode::read::decode(&active.wire)
        .map_err(|e| format!("failed to decode active generation bytecode: {e}"))?;
    let active_svc_to_name: HashMap<u32, &str> = active
        .actors_by_name
        .iter()
        .map(|(name, &idx)| (idx, name.as_str()))
        .collect();
    let mut old_abis: HashMap<&str, crate::durable_actors::ActorToolAbiMap> = HashMap::new();
    let mut new_abis: HashMap<&str, crate::durable_actors::ActorToolAbiMap> = HashMap::new();
    for (old_svc_idx, old_tool_idx) in mo_bytecode::called_actor_tools(&active_bc) {
        let Some(&actor_name) = active_svc_to_name.get(&old_svc_idx) else {
            continue;
        };
        let Some(old_svc) = active_bc.services.get(old_svc_idx as usize) else {
            continue;
        };
        let Some(old_tool) = old_svc.tools.get(old_tool_idx as usize) else {
            continue;
        };
        let tool_name = active_bc.string(old_tool.name);
        if tool_name.starts_with('%') {
            continue;
        }
        let Some(&new_svc_idx) = candidate.actors_by_name.get(actor_name) else {
            return Err(format!(
                "candidate program removed durable actor `{actor_name}`"
            ));
        };
        if !old_abis.contains_key(actor_name) {
            let map = actor_tool_abi_map(&active_bc, old_svc_idx).ok_or_else(|| {
                format!("could not inspect active durable actor `{actor_name}` call ABI")
            })?;
            old_abis.insert(actor_name, map);
        }
        if !new_abis.contains_key(actor_name) {
            let map = actor_tool_abi_map(cand_bc, new_svc_idx).ok_or_else(|| {
                format!("could not inspect candidate durable actor `{actor_name}` call ABI")
            })?;
            new_abis.insert(actor_name, map);
        }
        let Some((old_ro, old_is_res, old_schemas)) =
            old_abis.get(actor_name).and_then(|m| m.get(tool_name))
        else {
            continue;
        };
        match new_abis.get(actor_name).and_then(|m| m.get(tool_name)) {
            None => {
                return Err(format!(
                    "durable actor `{actor_name}` removed tool `{tool_name}` still called by the active generation; switch callers off `{tool_name}` in a prior push (expand-contract) or upgrade offline with `mo serve --upgrade`"
                ));
            }
            Some((new_ro, _, _)) if new_ro != old_ro => {
                return Err(format!(
                    "durable actor `{actor_name}` tool `{tool_name}` changed read-only/mutating mode while still called by the active generation; add a new tool first (expand-contract) or upgrade offline with `mo serve --upgrade`"
                ));
            }
            Some((_, new_is_res, new_schemas))
                if new_is_res != old_is_res || new_schemas != old_schemas =>
            {
                return Err(format!(
                    "durable actor `{actor_name}` tool `{tool_name}` changed its argument or return wire schema while still called by the active generation; add a new tool first (expand-contract) or upgrade offline with `mo serve --upgrade`"
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

impl UpgradeSync for HybridCoordinator {
    fn prepare(
        &self,
        bundle: &[u8],
        wire: &[u8],
        actor_contexts: &HashMap<String, Vec<u8>>,
        _context: &[u8],
        actor: Option<&str>,
        migration: Option<&str>,
    ) -> Result<(), String> {
        let selected_actor = actor.map(str::to_string).or_else(|| {
            inspect_bundle_actors(bundle).and_then(|(_, names)| names.into_iter().next())
        });
        let bc_file =
            load_bytecode(wire).map_err(|e| format!("bytecode failed verification: {e}"))?;
        let generation = extract_generation(bundle, wire.to_vec(), &bc_file)?;
        for (_, name, _) in &generation.actor_records {
            if !actor_contexts.contains_key(name) {
                return Err(format!(
                    "compiled candidate is missing context for durable actor `{name}`"
                ));
            }
        }
        let hosts = self.actor_hosts();
        for host in &hosts {
            if !generation.actors_by_name.contains_key(host.actor_name()) {
                return Err(format!(
                    "candidate program removed durable actor `{}`",
                    host.actor_name()
                ));
            }
        }
        let active_gen = {
            let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.active.clone()
        };
        check_live_actor_abi_compatibility(&active_gen, &generation, &bc_file)?;
        let prepared = mo_vm::PreparedUpgrade::compile(&generation.wire, self.runtime.engine)?;
        let prev = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.pending.replace(PendingUpgrade {
                prepared,
                generation,
                bundle: bundle.to_vec(),
                actor_contexts: actor_contexts.clone(),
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
        let (bundle, actor_contexts, driving_actor, migration, generation, shared_native) = {
            let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(ref p) = guard.pending else {
                return Err("no staged candidate generation".to_string());
            };
            (
                p.bundle.clone(),
                p.actor_contexts.clone(),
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
            let Some(peer_ctx) = actor_contexts.get(host.actor_name()) else {
                for peer in staged_peers {
                    peer.abort_staged_upgrade();
                }
                return Err(format!(
                    "compiled candidate is missing context for durable actor `{}`",
                    host.actor_name()
                ));
            };
            if let Err(err) = host.stage_peer_upgrade(
                bundle.clone(),
                generation.wire.clone(),
                peer_ctx.clone(),
                migration.clone(),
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
            let Some(new_ctx) = actor_contexts.get(name) else {
                for (h, p) in new_hosts {
                    h.shutdown();
                    remove_sqlite_store_files(&p);
                }
                for peer in staged_peers {
                    peer.abort_staged_upgrade();
                }
                return Err(format!(
                    "compiled candidate is missing context for durable actor `{name}`"
                ));
            };
            match self.spawn_new_actor_host(
                &bundle,
                &generation.wire,
                new_ctx,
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
                        remove_sqlite_store_files(&p);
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
                remove_sqlite_store_files(&p_db);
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
                    remove_sqlite_store_files(&db_path);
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
                    remove_sqlite_store_files(&db_path);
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

fn load_generation_image(
    wire: &[u8],
    limits: Limits,
    engine: mo_vm::Engine,
) -> Result<Image, String> {
    let bc = load_bytecode(wire).map_err(|e| format!("bytecode failed verification: {e}"))?;
    let init_limits = Limits {
        heap_size: limits.heap_size.min(MO_LIMIT_UPGRADE_RESTART_HEAP as usize),
        ..limits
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
        let Some((bundle, digest)) = bundle_from_path_opts(
            entry_raw,
            opts.library,
            true,
            true,
            opts.migration,
            &mut diags,
            &mut sources,
        ) else {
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
    wake_tx: Option<UnixStream>,
    path: PathBuf,
    handle: Option<JoinHandle<()>>,
}

impl Drop for MultiAdminMux {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.wake_tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

struct TimedAdminStream<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
    stop: &'a AtomicBool,
}

impl Read for TimedAdminStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(std::io::Error::new(ErrorKind::Interrupted, "stopped"));
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    ErrorKind::TimedOut,
                    "admin request deadline exceeded",
                ));
            }
            let slice = remaining.min(Duration::from_millis(50));
            let _ = self.stream.set_read_timeout(Some(slice));
            match self.stream.read(buf) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                other => return other,
            }
        }
    }
}

impl Write for TimedAdminStream<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

struct AdminSlotGuard(Arc<AtomicUsize>);

impl Drop for AdminSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn proxy_admin_stream(
    backend: &mut UnixStream,
    client: &mut UnixStream,
    max_bytes: usize,
    is_stream: bool,
    stop: &AtomicBool,
) -> std::io::Result<usize> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let _ = backend.set_nonblocking(true);
    let _ = client.set_nonblocking(false);
    let mut buf = [0u8; 8192];
    let mut copied = 0usize;
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 50_000_000,
    };
    while copied < max_bytes {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let (backend_rev, client_rev) = if is_stream {
            let mut fds = [
                PollFd::new(&*backend, PollFlags::IN),
                PollFd::new(&*client, PollFlags::IN),
            ];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) => continue,
                Ok(_) => (fds[0].revents(), fds[1].revents()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(std::io::Error::from(e)),
            }
        } else {
            let mut fds = [PollFd::new(&*backend, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) => continue,
                Ok(_) => (fds[0].revents(), PollFlags::empty()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(std::io::Error::from(e)),
            }
        };
        if backend_rev.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            let want = (max_bytes - copied).min(buf.len());
            match backend.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    client.write_all(&buf[..n])?;
                    let _ = client.flush();
                    copied += n;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e),
            }
        }
        if is_stream && client_rev.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
            break;
        }
        if is_stream && client_rev.contains(PollFlags::IN) {
            let _ = client.set_nonblocking(true);
            let mut probe = [0u8; 1];
            let closed = matches!(client.read(&mut probe), Ok(0));
            let _ = client.set_nonblocking(false);
            if closed {
                break;
            }
        }
    }
    Ok(copied)
}

struct ParsedAdminRequest {
    forward_wire: Vec<u8>,
    body: Vec<u8>,
    actor_selector: Option<String>,
    is_stream: bool,
}

fn query_actor_selector(target: &[u8]) -> Option<String> {
    let target_str = std::str::from_utf8(target).ok()?;
    let (_, query) = target_str.split_once('?')?;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "actor"
            && !v.is_empty()
        {
            return Some(v.to_string());
        }
    }
    None
}

fn strip_target_query(target: &[u8]) -> &[u8] {
    match target.iter().position(|&b| b == b'?') {
        Some(pos) => &target[..pos],
        None => target,
    }
}

fn header_actor_selector_checked(
    buf: &[u8],
    head: &crate::mcp::http::RequestHead,
) -> Result<Option<String>, i32> {
    let mut found: Option<String> = None;
    for field in &head.fields {
        if field.name.slice(buf).eq_ignore_ascii_case(b"x-mo-actor") {
            let val = std::str::from_utf8(field.value.slice(buf))
                .map_err(|_| 400)?
                .trim();
            if val.is_empty() {
                return Err(400);
            }
            if let Some(ref prev) = found
                && prev != val
            {
                return Err(400);
            }
            found = Some(val.to_string());
        }
    }
    Ok(found)
}

fn build_forward_wire(
    head_bytes: &[u8],
    head: &crate::mcp::http::RequestHead,
    body: &[u8],
    is_get: bool,
) -> Vec<u8> {
    let method = head.method.slice(head_bytes);
    let clean_target = strip_target_query(head.target.slice(head_bytes));
    let version = head.version.slice(head_bytes);
    let mut out = Vec::with_capacity(head_bytes.len() + body.len() + 32);
    out.extend_from_slice(method);
    out.push(b' ');
    out.extend_from_slice(clean_target);
    out.push(b' ');
    out.extend_from_slice(version);
    out.extend_from_slice(b"\r\n");
    for field in &head.fields {
        let name = field.name.slice(head_bytes);
        if name.eq_ignore_ascii_case(b"content-length")
            || name.eq_ignore_ascii_case(b"transfer-encoding")
            || name.eq_ignore_ascii_case(b"expect")
        {
            continue;
        }
        out.extend_from_slice(name);
        out.extend_from_slice(b": ");
        out.extend_from_slice(field.value.slice(head_bytes));
        out.extend_from_slice(b"\r\n");
    }
    if !is_get {
        let cl = format!("Content-Length: {}\r\n", body.len());
        out.extend_from_slice(cl.as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

fn read_admin_http_request<R: Read + Write>(stream: &mut R) -> Result<ParsedAdminRequest, i32> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_limit = MO_LIMIT_MCP_HEADER_BYTES as usize;
    let header_len = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos + 4;
        }
        if buf.len() > header_limit {
            return Err(431);
        }
        let n = stream.read(&mut chunk).map_err(|_| 408)?;
        if n == 0 {
            return Err(if buf.is_empty() { 0 } else { 400 });
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = match parse_headers(&buf[..header_len], HeaderLimits::default()) {
        Ok(h) => h,
        Err(HeaderProblem::TooLarge) => return Err(431),
        Err(HeaderProblem::Incomplete | HeaderProblem::Malformed) => return Err(400),
    };
    let header_actor = header_actor_selector_checked(&buf[..header_len], &head)?;
    let query_actor = query_actor_selector(head.target.slice(&buf[..header_len]));
    let actor_selector = header_actor.or(query_actor);

    let method = head.method.slice(&buf[..header_len]);
    let is_get = method == b"GET";
    let is_delete = method == b"DELETE";
    let mut body = Vec::new();
    if is_get {
        let status = stream_plan(&buf[..header_len], &head);
        if status != 0 {
            return Err(status);
        }
    } else if is_delete {
        for field in &head.fields {
            let name = field.name.slice(&buf[..header_len]);
            if name.eq_ignore_ascii_case(b"transfer-encoding") {
                return Err(400);
            }
            if name.eq_ignore_ascii_case(b"content-length") {
                let raw = field.value.slice(&buf[..header_len]);
                let trimmed = raw.trim_ascii();
                if trimmed != b"0" {
                    return Err(400);
                }
            }
        }
    } else {
        let (mut decoder, send_continue) =
            match body_plan(&buf[..header_len], &head, MO_LIMIT_MCP_BODY_BYTES as usize) {
                BodyPlan::Reject(code) => return Err(code),
                BodyPlan::Fixed {
                    length,
                    send_continue,
                    ..
                } => (BodyDecoder::fixed(length), send_continue),
                BodyPlan::Chunked { send_continue, .. } => (BodyDecoder::chunked(), send_continue),
            };
        if send_continue {
            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            let _ = stream.flush();
        }
        let leftover = &buf[header_len..];
        if !leftover.is_empty() {
            decoder.feed(leftover, BodyBounds::default(), &mut body)?;
        }
        while !decoder.is_complete() {
            let n = stream.read(&mut chunk).map_err(|_| 408)?;
            if n == 0 {
                return Err(400);
            }
            decoder.feed(&chunk[..n], BodyBounds::default(), &mut body)?;
        }
    }

    let forward_wire = build_forward_wire(&buf[..header_len], &head, &body, is_get || is_delete);
    Ok(ParsedAdminRequest {
        forward_wire,
        body,
        actor_selector,
        is_stream: is_get,
    })
}

fn parse_admin_tool_call(body: &[u8]) -> Option<(String, Option<String>)> {
    if body_marks(body)? > MO_LIMIT_MCP_ENVELOPE_NODES as usize {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let root = parse_json_strict(text, 128)?;
    let params = root.get("params")?;
    let name = params.get("name")?.as_str()?.to_string();
    let mig_module = params
        .get("arguments")
        .and_then(|a| a.get("migration"))
        .and_then(JsonValue::as_str)
        .and_then(|full| full.rsplit_once('.').map(|(m, _)| m.to_string()));
    Some((name, mig_module))
}

fn select_admin_target<'a>(
    req: &ParsedAdminRequest,
    hosts: &'a [Arc<DurableActorHost>],
    pinned_upgrade: &mut Option<String>,
) -> Option<&'a Arc<DurableActorHost>> {
    if let Some(ref sel) = req.actor_selector {
        return hosts.iter().find(|h| h.matches_selector(sel));
    }
    if hosts.len() == 1 {
        return hosts.first();
    }
    let (tool_name, mig_module) = parse_admin_tool_call(&req.body)?;
    if tool_name == "mo-overview" {
        return hosts.first();
    }
    if tool_name == "mo-upgrade-open" {
        let chosen = mig_module
            .as_deref()
            .and_then(|m| hosts.iter().find(|h| h.matches_selector(m)))
            .or_else(|| hosts.first());
        *pinned_upgrade = chosen.map(|h| h.actor_name().to_string());
        return chosen;
    }
    if tool_name == "mo-upgrade-page" || tool_name == "mo-upgrade-commit" {
        if let Some(ref pinned) = *pinned_upgrade
            && let Some(found) = hosts.iter().find(|h| h.actor_name() == pinned)
        {
            return Some(found);
        }
        return hosts.first();
    }
    None
}

fn build_admin_actor_error_response(actor_selector: Option<&str>, actor_names: &[&str]) -> Vec<u8> {
    let msg = if let Some(sel) = actor_selector {
        format!(
            "durable actor `{sel}` was not found (available: {})",
            actor_names.join(", ")
        )
    } else {
        format!(
            "multiple durable actors exist ({}); pass --actor NAME",
            actor_names.join(", ")
        )
    };
    let body = rpc_error(None, -32602, &msg).to_compact_json();
    http_response(400, &body)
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
    let (wake_rx, wake_tx) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(err) => {
            let _ = writeln!(
                errors,
                "error E1409: mo serve could not open admin wakeup socket: {err}"
            );
            return Err(1);
        }
    };
    let _ = wake_rx.set_nonblocking(true);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let max_resp_bytes = (MO_LIMIT_MCP_RESPONSE_BYTES + MO_LIMIT_MCP_HEADER_BYTES) as usize;
    let total_read_budget = Duration::from_micros(MO_LIMIT_MCP_HEADER_US + MO_LIMIT_MCP_BODY_US);
    let write_budget = Duration::from_micros(MO_LIMIT_MCP_WRITE_US);
    let max_workers = MO_LIMIT_MCP_CONNECTIONS as usize;
    let active_workers = Arc::new(AtomicUsize::new(0));
    let pinned_upgrade = Arc::new(Mutex::new(None::<String>));
    let handle = thread::spawn(move || {
        use rustix::event::{PollFd, PollFlags, poll};
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            workers.retain(|h| !h.is_finished());
            match listener.accept() {
                Ok((mut client, _)) => {
                    let prev = active_workers.fetch_add(1, Ordering::AcqRel);
                    if prev >= max_workers {
                        active_workers.fetch_sub(1, Ordering::AcqRel);
                        let _ = client.set_nonblocking(false);
                        let _ = client.set_write_timeout(Some(Duration::from_secs(1)));
                        let _ = client.write_all(&http_response(503, ""));
                        let _ = client.flush();
                        continue;
                    }
                    let guard = AdminSlotGuard(Arc::clone(&active_workers));
                    let coord_ref = Arc::clone(&coord);
                    let stop_ref = Arc::clone(&stop_flag);
                    let pinned_ref = Arc::clone(&pinned_upgrade);
                    if let Ok(worker) = thread::Builder::new()
                        .name("mo-admin-mux".to_string())
                        .spawn(move || {
                            let _guard = guard;
                            let _ = client.set_nonblocking(false);
                            let _ = client.set_write_timeout(Some(write_budget));
                            let deadline = Instant::now() + total_read_budget;
                            let req = {
                                let mut timed = TimedAdminStream {
                                    stream: &mut client,
                                    deadline,
                                    stop: &stop_ref,
                                };
                                read_admin_http_request(&mut timed)
                            };
                            let req = match req {
                                Ok(r) => r,
                                Err(0) => return,
                                Err(status) => {
                                    let resp = http_response(status, "");
                                    let _ = client.write_all(&resp);
                                    let _ = client.flush();
                                    return;
                                }
                            };
                            let hosts = coord_ref.actor_hosts();
                            let target = {
                                let mut pinned =
                                    pinned_ref.lock().unwrap_or_else(PoisonError::into_inner);
                                select_admin_target(&req, &hosts, &mut pinned).cloned()
                            };
                            let Some(host) = target else {
                                let names: Vec<&str> =
                                    hosts.iter().map(|h| h.actor_name()).collect();
                                let resp = build_admin_actor_error_response(
                                    req.actor_selector.as_deref(),
                                    &names,
                                );
                                let _ = client.write_all(&resp);
                                let _ = client.flush();
                                return;
                            };
                            if let Ok(mut backend) = host.forward_admin_http(&req.forward_wire) {
                                let _ = proxy_admin_stream(
                                    &mut backend,
                                    &mut client,
                                    max_resp_bytes,
                                    req.is_stream,
                                    &stop_ref,
                                );
                                let _ = client.flush();
                            }
                        })
                    {
                        workers.push(worker);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    let mut fds = [
                        PollFd::new(&listener, PollFlags::IN),
                        PollFd::new(&wake_rx, PollFlags::IN),
                    ];
                    let _ = poll(&mut fds, None);
                }
                Err(_) => break,
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });
    Ok(MultiAdminMux {
        stop,
        wake_tx: Some(wake_tx),
        path: sock_path.to_path_buf(),
        handle: Some(handle),
    })
}

fn main_declares_env(file: &BytecodeFile, main_fn: u32) -> bool {
    file.functions.get(main_fn as usize).is_some_and(|func| {
        func.parameters
            .iter()
            .any(|p| file.types.get(p.ty).capability == Some(Capability::Env))
    })
}

fn build_generation_env(
    main_has_env: bool,
    bind: Option<&str>,
    port: Option<u16>,
    locked_port: Option<u16>,
    allow_host: Option<&str>,
) -> Vec<(String, String)> {
    if !main_has_env {
        return Vec::new();
    }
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
    if let Err(msg) = crate::store_path::validate_data_dir(opts.data_dir) {
        let _ = writeln!(errors, "error E1409: {msg}");
        let _ = errors.flush();
        return 1;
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

    let scheduler_image = match load_generation_image(&initial_gen.wire, opts.limits, opts.engine) {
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
                precompiled: None,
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
    let main_has_env = main_declares_env(compiled.image.file(), initial_gen.main_fn);
    let env = build_generation_env(
        main_has_env,
        opts.bind,
        opts.port,
        cur_locked,
        opts.allow_host,
    );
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

    struct TwoActorSetup {
        dir: PathBuf,
        coord: Arc<HybridCoordinator>,
        upgrade_rx: mo_vm::CodeUpgradeReceiver,
        v1_wire: Vec<u8>,
        v2_bundle: Vec<u8>,
        v2_wire: Vec<u8>,
        v2_actor_contexts: HashMap<String, Vec<u8>>,
        v1_ptr: usize,
    }

    fn setup_two_actor_coordinator(tag: &str, engine: mo_vm::Engine) -> TwoActorSetup {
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
        let mut sources_v2 = SourceMap::new();
        let mut diags_v2 = DiagBag::new();
        let compiled_v2 = compile_bundle_for(
            &v2_bundle,
            None,
            None,
            None,
            None,
            [0u8; 32],
            Some("Alpha"),
            &mut diags_v2,
            &mut sources_v2,
        )
        .expect("compile v2");
        let v1_wire = compiled.wire.clone();
        let initial_gen = extract_generation(&v1_bundle, compiled.wire, compiled.image.file())
            .expect("initial generation");
        let actors = extract_durable_actors(&v1_bundle, compiled.image.file());
        assert_eq!(actors.len(), 2);

        let sched_v1 =
            load_generation_image(&v1_wire, Limits::default(), engine).expect("sched v1");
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
                    precompiled: None,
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
        TwoActorSetup {
            dir,
            coord,
            upgrade_rx,
            v1_wire,
            v2_bundle,
            v2_wire: compiled_v2.wire,
            v2_actor_contexts: compiled_v2.actor_contexts,
            v1_ptr,
        }
    }

    #[test]
    fn peer_commit_failure_records_split_brain_and_does_not_promote_active() {
        let s = setup_two_actor_coordinator("peer-fail", mo_vm::Engine::Vm);
        s.coord
            .prepare(
                &s.v2_bundle,
                &s.v2_wire,
                &s.v2_actor_contexts,
                &[],
                Some("Alpha"),
                None,
            )
            .expect("prepare v2");
        s.coord.prepare_activation().expect("stage peer Beta");

        let beta = s
            .coord
            .actor_hosts()
            .into_iter()
            .find(|h| h.actor_name() == "Beta")
            .expect("Beta host");
        beta.shutdown();

        let err = s
            .coord
            .commit()
            .expect_err("peer commit failure must return Err instead of silent split-brain");
        assert!(
            err.contains("Beta") && err.contains("--upgrade"),
            "unexpected error: {err}"
        );
        assert!(s.coord.split_brain_error().is_some());
        assert_eq!(s.coord.active_wire(), s.v1_wire);

        for host in s.coord.actor_hosts() {
            host.shutdown();
        }
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    #[test]
    fn scheduler_activation_failure_records_split_brain_and_does_not_promote_active() {
        let s = setup_two_actor_coordinator("sched-fail", mo_vm::Engine::Vm);
        s.coord
            .prepare(
                &s.v2_bundle,
                &s.v2_wire,
                &s.v2_actor_contexts,
                &[],
                Some("Alpha"),
                None,
            )
            .expect("prepare v2");
        s.coord.prepare_activation().expect("stage peer Beta");
        drop(s.upgrade_rx);

        let err = s
            .coord
            .commit()
            .expect_err("scheduler activation failure must return Err");
        assert!(
            err.contains("scheduler activation failed") && err.contains("--upgrade"),
            "unexpected error: {err}"
        );
        assert!(s.coord.split_brain_error().is_some());
        assert_eq!(s.coord.active_wire(), s.v1_wire);

        for host in s.coord.actor_hosts() {
            host.shutdown();
        }
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    #[test]
    fn hybrid_startup_and_push_share_single_native_code_across_scheduler_and_actors() {
        if !mo_vm::Engine::Jit.is_available() {
            return;
        }
        let s = setup_two_actor_coordinator("shared-native", mo_vm::Engine::Jit);
        assert_ne!(s.v1_ptr, 0);
        for host in s.coord.actor_hosts() {
            assert_eq!(host.native_ptr_id(), s.v1_ptr);
        }

        s.coord
            .prepare(
                &s.v2_bundle,
                &s.v2_wire,
                &s.v2_actor_contexts,
                &[],
                Some("Alpha"),
                None,
            )
            .expect("prepare v2");
        let v2_shared = s
            .coord
            .pending_shared_native()
            .expect("pending shared native");
        let v2_ptr = v2_shared.ptr_id();
        assert_ne!(v2_ptr, 0);
        assert_ne!(v2_ptr, s.v1_ptr);

        let mut mismatch_img =
            load_generation_image(&s.v1_wire, Limits::default(), mo_vm::Engine::Jit)
                .expect("v1 img");
        assert!(!mismatch_img.attach_shared_native(&v2_shared));

        s.coord.prepare_activation().expect("stage peer Beta");
        let beta = s
            .coord
            .actor_hosts()
            .into_iter()
            .find(|h| h.actor_name() == "Beta")
            .expect("Beta host");
        beta.commit_staged_upgrade().expect("commit Beta");
        assert_eq!(beta.native_ptr_id(), v2_ptr);

        drop(s.upgrade_rx);
        for host in s.coord.actor_hosts() {
            host.shutdown();
        }
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    struct MemStream {
        input: std::io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl MemStream {
        fn new(bytes: &[u8]) -> Self {
            Self {
                input: std::io::Cursor::new(bytes.to_vec()),
                output: Vec::new(),
            }
        }
    }

    impl Read for MemStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for MemStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn multi_admin_mux_handles_query_actor_chunked_and_formatted_json() {
        let body = "{ \"jsonrpc\" : \"2.0\" , \"id\" : 1 , \"method\" : \"tools/call\" , \"params\" : { \"name\" : \"mo-upgrade-open\" , \"arguments\" : { \"migration\" : \"BetaMod.migrate\" } } }";
        let raw = format!(
            "POST /mcp?actor=Beta HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        );
        let mut stream = MemStream::new(raw.as_bytes());
        let parsed = read_admin_http_request(&mut stream).expect("chunked admin request");
        assert_eq!(parsed.actor_selector.as_deref(), Some("Beta"));
        assert_eq!(parsed.body, body.as_bytes());
        let wire = String::from_utf8(parsed.forward_wire).expect("utf8 wire");
        assert!(wire.starts_with("POST /mcp HTTP/1.1\r\n"));
        assert!(!wire.contains("Transfer-Encoding"));
        assert!(wire.contains(&format!("Content-Length: {}\r\n", body.len())));
        let (tool, mig) = parse_admin_tool_call(&parsed.body).expect("parsed tool call");
        assert_eq!(tool, "mo-upgrade-open");
        assert_eq!(mig.as_deref(), Some("BetaMod"));
    }

    #[test]
    fn multi_admin_mux_rejects_smuggled_headers_and_escapes_json_errors() {
        let smuggled = b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let mut stream = MemStream::new(smuggled);
        assert_eq!(read_admin_http_request(&mut stream).err(), Some(400));

        let dup_cl = b"POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{}";
        let mut stream2 = MemStream::new(dup_cl);
        assert_eq!(read_admin_http_request(&mut stream2).err(), Some(400));

        let resp = build_admin_actor_error_response(
            Some("bad\"actor\\inject\n{\"fake\":true}"),
            &["Alpha", "Beta"],
        );
        let resp_str = String::from_utf8(resp).expect("utf8 resp");
        let (_, json_body) = resp_str.split_once("\r\n\r\n").expect("http split");
        let parsed = parse_json_strict(json_body, 16).expect("valid escaped json-rpc error");
        let msg = parsed
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(JsonValue::as_str)
            .expect("error message");
        assert!(msg.contains("bad\"actor\\inject\n{\"fake\":true}"));
    }

    #[test]
    fn remove_sqlite_store_files_removes_sidecars() {
        let dir = std::env::temp_dir().join(format!("mo-sidecar-cleanup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let base = dir.join("Gamma.sqlite");
        let paths = [
            base.clone(),
            dir.join("Gamma.sqlite-journal"),
            dir.join("Gamma.sqlite-wal"),
            dir.join("Gamma.sqlite-shm"),
        ];
        for p in &paths {
            std::fs::write(p, b"test").expect("write sidecar");
        }
        remove_sqlite_store_files(&base);
        for p in &paths {
            assert!(!p.exists(), "expected {} to be deleted", p.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_generation_env_gates_ambient_env_on_capability() {
        let empty = build_generation_env(false, Some("127.0.0.1"), Some(8080), None, None);
        assert!(empty.is_empty());

        let populated = build_generation_env(
            true,
            Some("127.0.0.1"),
            Some(8080),
            Some(9090),
            Some("example.com"),
        );
        assert!(
            populated
                .iter()
                .any(|(k, v)| k == "MO_BIND" && v == "127.0.0.1")
        );
        assert!(populated.iter().any(|(k, v)| k == "MO_PORT" && v == "9090"));
        assert!(
            populated
                .iter()
                .any(|(k, v)| k == "MO_ALLOW_HOST" && v == "example.com")
        );
    }

    #[test]
    fn admin_mux_enforces_total_deadline_bounded_copy_and_instant_drop() {
        let (mut client, mut server) = UnixStream::pair().expect("pair");
        let stop = AtomicBool::new(false);
        let writer = thread::spawn(move || {
            let _ = client.write_all(b"POST /mcp HTTP/1.1\r\nHost: localhost\r\n");
            thread::sleep(Duration::from_millis(120));
            let _ = client.write_all(b"\r\n");
        });
        let mut timed = TimedAdminStream {
            stream: &mut server,
            deadline: Instant::now() + Duration::from_millis(40),
            stop: &stop,
        };
        let err = read_admin_http_request(&mut timed).err();
        assert_eq!(err, Some(408));
        let _ = writer.join();

        let (mut back_tx, mut back_rx) = UnixStream::pair().expect("back pair");
        let (mut cli_tx, mut cli_rx) = UnixStream::pair().expect("cli pair");
        let feeder = thread::spawn(move || {
            let _ = back_tx.write_all(&vec![b'x'; 20_000]);
        });
        let drain_stop = AtomicBool::new(false);
        let reader = thread::spawn(move || {
            let mut got = Vec::new();
            let _ = cli_rx.read_to_end(&mut got);
            got
        });
        let copied =
            proxy_admin_stream(&mut back_rx, &mut cli_tx, 4096, false, &drain_stop).expect("copy");
        drop(back_rx);
        drop(cli_tx);
        let out = reader.join().expect("reader");
        let _ = feeder.join();
        assert_eq!(copied, 4096);
        assert_eq!(out.len(), 4096);

        let (mut back2_tx, mut back2_rx) = UnixStream::pair().expect("back2 pair");
        let (mut cli2_tx, _cli2_rx) = UnixStream::pair().expect("cli2 pair");
        let _ = back2_tx.write_all(&vec![b'y'; 1024]);
        let stopped = AtomicBool::new(true);
        let copied2 =
            proxy_admin_stream(&mut back2_rx, &mut cli2_tx, 1024, false, &stopped).expect("stop");
        assert_eq!(copied2, 0);

        let (mut del_tx, mut del_rx) = UnixStream::pair().expect("delete pair");
        let del_writer = thread::spawn(move || {
            let _ = del_tx.write_all(
                b"DELETE /mcp?actor=Alpha HTTP/1.1\r\nHost: localhost\r\nMcp-Session-Id: abc\r\n\r\n",
            );
        });
        let mut del_timed = TimedAdminStream {
            stream: &mut del_rx,
            deadline: Instant::now() + Duration::from_secs(2),
            stop: &stop,
        };
        let del_req = read_admin_http_request(&mut del_timed).expect("DELETE /mcp accepted");
        assert_eq!(del_req.actor_selector.as_deref(), Some("Alpha"));
        assert!(
            del_req
                .forward_wire
                .starts_with(b"DELETE /mcp HTTP/1.1\r\n")
        );
        assert!(
            !del_req
                .forward_wire
                .windows(14)
                .any(|w| w.eq_ignore_ascii_case(b"content-length"))
        );
        let _ = del_writer.join();

        let dir = std::env::temp_dir().join(format!("mo-mux-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let sock_path = dir.join("admin.sock");
        let s = setup_two_actor_coordinator("mux-drop", mo_vm::Engine::Vm);
        let mut err_buf = Vec::new();
        let mux = start_multi_admin_mux(&sock_path, Arc::clone(&s.coord), &mut err_buf)
            .expect("start mux");
        let mut init_cli = UnixStream::connect(&sock_path).expect("connect init");
        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
        let init_req = format!(
            "POST /mcp?actor=Alpha HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\n\r\n{init_body}",
            init_body.len()
        );
        init_cli.write_all(init_req.as_bytes()).expect("write init");
        let _ = init_cli.shutdown(std::net::Shutdown::Write);
        let mut init_resp = String::new();
        init_cli.read_to_string(&mut init_resp).expect("read init");
        let sid = init_resp
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            })
            .expect("session id in init response");

        let mut sse_cli = UnixStream::connect(&sock_path).expect("connect sse");
        let sse_req = format!(
            "GET /mcp?actor=Alpha HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nMcp-Session-Id: {sid}\r\n\r\n"
        );
        sse_cli.write_all(sse_req.as_bytes()).expect("write sse");
        let mut sse_head = [0u8; 64];
        let n = sse_cli.read(&mut sse_head).expect("read sse head");
        assert!(
            std::str::from_utf8(&sse_head[..n])
                .unwrap_or("")
                .starts_with("HTTP/1.1 200 ")
        );

        let mut del_cli = UnixStream::connect(&sock_path).expect("connect del");
        let del_wire = format!(
            "DELETE /mcp?actor=Alpha HTTP/1.1\r\nHost: localhost\r\nMcp-Session-Id: {sid}\r\n\r\n"
        );
        del_cli.write_all(del_wire.as_bytes()).expect("write del");
        let _ = del_cli.shutdown(std::net::Shutdown::Write);
        let mut del_resp = String::new();
        del_cli.read_to_string(&mut del_resp).expect("read del");
        assert!(
            del_resp.starts_with("HTTP/1.1 204 "),
            "expected 204 on DELETE /mcp while SSE open, got: {del_resp}"
        );
        drop(sse_cli);

        let drop_start = Instant::now();
        drop(mux);
        assert!(
            drop_start.elapsed() < Duration::from_millis(250),
            "MultiAdminMux drop should wake poll immediately: {:?}",
            drop_start.elapsed()
        );
        drop(s.upgrade_rx);
        for host in s.coord.actor_hosts() {
            host.shutdown();
        }
        let _ = std::fs::remove_dir_all(&s.dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
