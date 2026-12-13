mod request;
mod tools;
mod upgrade;
mod views;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use mo_bytecode::{BytecodeFile, FNV_OFFSET, NO_INDEX, TypeKind, fnv1a};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_LIMIT_BUNDLE_BYTES, MO_LIMIT_EXPORT_PAGE_BYTES, MO_LIMIT_EXPORT_SCRATCH,
    MO_LIMIT_MCP_BIGINT_DIGITS, MO_LIMIT_MCP_BODY_BYTES, MO_LIMIT_MCP_BODY_US, MO_LIMIT_MCP_BURST,
    MO_LIMIT_MCP_CATALOG_MEMORY, MO_LIMIT_MCP_CHUNKS, MO_LIMIT_MCP_CONNECTIONS,
    MO_LIMIT_MCP_ENVELOPE_NODES, MO_LIMIT_MCP_HEADER_BYTES, MO_LIMIT_MCP_HEADER_FIELDS,
    MO_LIMIT_MCP_HEADER_US, MO_LIMIT_MCP_HEADER_WORK, MO_LIMIT_MCP_INGRESS_BYTES,
    MO_LIMIT_MCP_LINE_BYTES, MO_LIMIT_MCP_PAYLOAD_NODES, MO_LIMIT_MCP_RATE,
    MO_LIMIT_MCP_REQUEST_MEMORY, MO_LIMIT_MCP_REQUEST_WORK, MO_LIMIT_MCP_RESPONSE_BYTES,
    MO_LIMIT_MCP_RESPONSE_NODES, MO_LIMIT_MCP_SESSION_ID_BYTES, MO_LIMIT_MCP_SESSIONS,
    MO_LIMIT_MCP_STREAM_BYTES, MO_LIMIT_MCP_TRAILER_BYTES, MO_LIMIT_MCP_TRAILER_FIELDS,
    MO_LIMIT_MCP_VALUE_DEPTH, MO_LIMIT_MCP_VIEW_BYTES, MO_LIMIT_MCP_VIEW_MEMORY,
    MO_LIMIT_MCP_VIEW_NAME_BYTES, MO_LIMIT_MCP_VIEW_TIMERS, MO_LIMIT_MCP_WRITE_US,
    MO_LIMIT_SERVICE_FAILURE_WINDOW_US, MO_LIMIT_SERVICE_RESTART_WINDOW_US,
    MO_LIMIT_UPGRADE_COMMIT_US, MO_LIMIT_UPGRADE_QUIESCE_US, MO_LIMIT_UPGRADE_SLOT_IDLE_US,
};
use mo_heap::saved::decode_value;
use mo_heap::{Heap, Value};
use mo_host::HostContext;
use mo_vm::{Image, Limits, Outcome, Process};

use crate::binary::export::{
    ExportIdentity, ExportPin, create_export_pin, create_failure_export_pin, export_page_bounds,
};
use crate::binary::failure::read_failure_record;
use crate::binary::upload::{UploadPageStatus, UploadStage};
use crate::binary::{hex_decode_exact, hex_encode, sha256_bytes};
use crate::listener::{
    ConnectionKey, EVENT_ERROR, EVENT_READABLE, EVENT_WRITABLE, Interest, Listener, ListenerStatus,
    ListenerTime, WaitRequest, wait_pair,
};
use crate::service_loop::swap::PreparedSwap;
use crate::service_loop::{ServiceEvent, ServiceEventSummary, ServiceLoop, ServiceStatus};
use crate::store::programs::{ActivationStatus, StoreActivation, StoredProgram};
use crate::store::{StoreRecord, StoreRecordKind};
use crate::upgrade::bundle::BundleSource;
use crate::upgrade::compile::{CompileJob, CompilePoll, compile_image_sync_for};
use crate::upgrade::{
    UpgradeChildren, UpgradeReport, compare_programs, program_metadata, run_migration_state,
};

use super::descriptor::build_descriptor;
use super::value::{ValueBridge, ValueBridgeStatus};
use super::{Pf, ProtocolFunctions, body_marks, build_protocol_image, choice_field};

const PROTOCOL_VERSION_TEXT: &str = "0.1.0";

pub trait UpgradeSync: Send + Sync {
    fn prepare(
        &self,
        bundle: &[u8],
        old_bundle: Option<&[u8]>,
        context: &[u8],
        actor: Option<&str>,
        migration: Option<&str>,
    ) -> Result<(), String>;
    fn begin_quiesce(&self, force_purge: bool) -> Result<(), String>;
    fn poll_quiesce(&self) -> Option<Result<(), String>>;
    fn prepare_activation(&self) -> Result<(), String>;
    fn commit(&self);
    fn poll_commit(&self) -> Option<Result<(), String>> {
        Some(Ok(()))
    }
    fn abort(&self);
}

struct StagedPeerUpgrade {
    activation: StoreActivation,
    prepared: PreparedSwap,
    program: StoredProgram,
    ordinal: u64,
    old_source: [u8; 32],
    candidate_digest: [u8; 32],
    migration: Option<String>,
}

pub struct AdminConfig {
    pub listener: Listener,
    pub executable: PathBuf,
    pub library: Option<PathBuf>,
    pub children: UpgradeChildren,
    pub actor: Option<String>,
    pub upgrade_sync: Option<Arc<dyn UpgradeSync>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnPhase {
    Headers,
    Continue,
    Body,
    Write,
    Stream,
    UpgradeWait,
}

struct SessionSlot {
    id: String,
    admin: bool,
    live: bool,
    stream_conn: Option<usize>,
}

struct Connection {
    key: ConnectionKey,
    admin: bool,
    phase: ConnPhase,
    deadline_us: u64,
    authenticated: bool,
    input: Vec<u8>,
    body: Vec<u8>,
    output: Vec<u8>,
    write_offset: usize,
    http_version_header: Option<String>,
    body_fixed_remaining: Option<usize>,
    body_chunked: bool,
    chunk_buf: Vec<u8>,
    request_id_json: Option<String>,
    session_idx: Option<usize>,
    stream_queue: Vec<u8>,
}

struct UpgradeState {
    active_program: Option<StoredProgram>,
    slot: Option<String>,
    base: [u8; 32],
    candidate: [u8; 32],
    migration: Option<String>,
    stage: Option<UploadStage>,
    touched_us: u64,
    job: Option<CompileJob>,
    compiled_result: Option<Result<crate::upgrade::UpgradeImage, (u16, &'static str, String)>>,
    waiting_conn: Option<usize>,
    waiting_req_id_json: Option<String>,
    force_purge: bool,
    executable: PathBuf,
    library: Option<PathBuf>,
    children: UpgradeChildren,
    actor: Option<String>,
    upgrade_sync: Option<Arc<dyn UpgradeSync>>,
}

pub struct ProtocolServer {
    protocol: Rc<Image>,
    fns: ProtocolFunctions,
    service: ServiceLoop,
    listener: Listener,
    admin_listener: Option<Listener>,
    authorities: Vec<String>,
    admin_authorities: Vec<String>,
    catalog_json_primary: Value,
    catalog_json_admin: Value,
    descriptor_val: Value,
    descriptor_ty: u32,
    _catalog_heap: Heap,
    connections: Vec<Option<Connection>>,
    sessions: Vec<SessionSlot>,
    state_export: Option<ExportPin>,
    failure_export: Option<ExportPin>,
    rate_at: [u64; 2],
    rate_credit: [u64; 2],
    started_us: u64,
    now: ListenerTime,
    view_scratch_peak: usize,
    upgrade: Option<UpgradeState>,
    staged_peer_upgrade: Option<StagedPeerUpgrade>,
    closing: bool,
    event_sink: Box<dyn FnMut(&ServiceEvent)>,
}

impl ProtocolServer {
    pub fn new(
        service: ServiceLoop,
        listener: Listener,
        authorities: Vec<String>,
        admin: Option<AdminConfig>,
        event_sink: Box<dyn FnMut(&ServiceEvent)>,
    ) -> Result<Self, String> {
        let (protocol, fns) = build_protocol_image()?;
        {
            let mut auth_proc = Process::new(
                &protocol,
                Limits::default(),
                HostContext::stdio(Vec::new(), Vec::new()),
            );
            let mut list_items = VecDeque::with_capacity(authorities.len());
            for a in &authorities {
                let tv = auth_proc
                    .heap()
                    .alloc_text(a.clone())
                    .map_err(|_| "out of memory".to_string())?;
                list_items.push_back(tv);
            }
            let auth_list = auth_proc
                .heap()
                .alloc_list(list_items)
                .map_err(|_| "out of memory".to_string())?;
            let (out, _) = auth_proc.call_with_budget(
                fns.get(Pf::Authority),
                vec![auth_list],
                MO_LIMIT_MCP_REQUEST_WORK,
            );
            match out {
                Outcome::Returned(v) if v.as_bool() => {}
                _ => return Err("the server configuration was refused".to_string()),
            }
        }
        let now = listener.now();
        let (catalog_heap, descriptor_ty, descriptor_val, catalog_primary, catalog_admin) =
            prepare_catalogs(&protocol, &fns, service.image(), service.service_index())?;

        let (admin_listener, upgrade) = match admin {
            Some(cfg) => {
                let active_program = service.store().read_program().ok().flatten();
                let up = UpgradeState {
                    active_program,
                    slot: None,
                    base: [0u8; 32],
                    candidate: [0u8; 32],
                    migration: None,
                    stage: None,
                    touched_us: now.monotonic_us,
                    job: None,
                    compiled_result: None,
                    waiting_conn: None,
                    waiting_req_id_json: None,
                    force_purge: false,
                    executable: cfg.executable,
                    library: cfg.library,
                    children: cfg.children,
                    actor: cfg.actor,
                    upgrade_sync: cfg.upgrade_sync,
                };
                (Some(cfg.listener), Some(up))
            }
            None => (None, None),
        };

        let admin_authorities = vec!["localhost".to_string(), "127.0.0.1".to_string()];
        let cap = (2 * MO_LIMIT_MCP_CONNECTIONS) as usize;
        let mut connections = Vec::with_capacity(cap);
        for _ in 0..cap {
            connections.push(None);
        }

        let full_burst = MO_LIMIT_MCP_BURST * 1_000_000;
        Ok(Self {
            protocol: Rc::new(protocol),
            fns,
            service,
            listener,
            admin_listener,
            authorities,
            admin_authorities,
            catalog_json_primary: catalog_primary,
            catalog_json_admin: catalog_admin,
            descriptor_val,
            descriptor_ty,
            _catalog_heap: catalog_heap,
            connections,
            sessions: Vec::new(),
            state_export: None,
            failure_export: None,
            rate_at: [now.monotonic_us, now.monotonic_us],
            rate_credit: [full_burst, full_burst],
            started_us: now.monotonic_us,
            now,
            view_scratch_peak: 0,
            upgrade,
            staged_peer_upgrade: None,
            closing: false,
            event_sink,
        })
    }

    pub fn stage_peer_upgrade(
        &mut self,
        bundle: &[u8],
        context: &[u8],
        actor_name: &str,
        migration: Option<&str>,
        library: Option<&std::path::Path>,
        build_digest: [u8; 32],
    ) -> Result<(), String> {
        self.staged_peer_upgrade = None;
        let active = self
            .upgrade
            .as_ref()
            .and_then(|u| u.active_program.clone())
            .or_else(|| self.service.store().read_program().ok().flatten())
            .ok_or_else(|| format!("actor `{actor_name}` has no active recorded program"))?;
        let next_ordinal = active.ordinal + 1;
        let existing_ctx = (!context.is_empty()).then_some(context);
        let old_meta = program_metadata(&active);

        let files_only_ctx = (!context.is_empty()).then(|| {
            crate::binary::compile_context::read_compile_context(context)
                .and_then(|c| {
                    crate::binary::compile_context::write_compile_context("", &c.files, None)
                        .map(|(b, _)| b)
                })
                .unwrap_or_else(|| context.to_vec())
        });
        let try_compile = |mig: Option<&str>| -> Result<
            (crate::upgrade::UpgradeImage, Option<String>, UpgradeReport),
            String,
        > {
            let mut rep = UpgradeReport {
                base: Some(active.source),
                candidate: Some(sha256_bytes(bundle)),
                ordinal: active.ordinal,
                head: self.service.sequence(),
                ..UpgradeReport::default()
            };
            let old_input = mig.map(|_| active.bundle.as_slice());
            let ctx_input = if mig.is_some() {
                existing_ctx
            } else {
                files_only_ctx.as_deref()
            };
            let Some(img) = compile_image_sync_for(
                BundleSource::Candidate(bundle),
                old_input,
                mig,
                ctx_input,
                library,
                Some(actor_name),
                build_digest,
                next_ordinal,
                &mut rep,
            ) else {
                return Err(rep.message);
            };
            let next_meta = program_metadata(&img.program);
            if !compare_programs(
                &active,
                old_meta.as_ref(),
                &img.program,
                next_meta.as_ref(),
                mig,
                &mut rep,
            ) {
                return Err(rep.message);
            }
            Ok((img, mig.map(str::to_string), rep))
        };

        let (cand_img, chosen_mig, mut report) = match migration {
            None => try_compile(None)?,
            Some(m) => match try_compile(None) {
                Ok(ok) => ok,
                Err(_) => try_compile(Some(m))?,
            },
        };

        let old_state_type_name = self
            .service
            .file()
            .types
            .get(self.service.service_def().state_type)
            .name
            .as_deref();
        let Some(migrated_bytes) = run_migration_state(
            &cand_img.image,
            cand_img.service,
            chosen_mig.as_deref(),
            old_state_type_name,
            self.service.encoded_state(),
            true,
            cand_img.schema_synthesized,
            &mut report,
        ) else {
            return Err(report.message);
        };
        let head = self.service.sequence();
        let prev_snap = StoreRecord {
            kind: StoreRecordKind::State,
            sequence: head,
            image: self.service.image_key(),
            bytes: self.service.encoded_state().to_vec(),
        };
        let next_snap = StoreRecord {
            kind: StoreRecordKind::State,
            sequence: head,
            image: cand_img.program.image,
            bytes: migrated_bytes.clone(),
        };
        report.activated = true;
        report.ordinal = cand_img.program.ordinal;
        report.head = head;
        report.message = format!(
            "activated ordinal {} at sequence {}",
            cand_img.program.ordinal, head
        );
        let report_json = report.to_json(chosen_mig.as_deref());
        let activation = StoreActivation {
            previous: active.clone(),
            candidate: cand_img.program.clone(),
            previous_state: prev_snap,
            candidate_state: next_snap,
            migration: chosen_mig.clone().unwrap_or_default(),
            report_json,
        };
        let cand_prog = cand_img.program.clone();
        let cand_digest = sha256_bytes(bundle);
        let prepared = self
            .service
            .prepare_swap(
                cand_img.image,
                cand_img.service,
                migrated_bytes,
                self.now.monotonic_us,
            )
            .map_err(|_| format!("failed to prepare candidate state for actor `{actor_name}`"))?;
        self.staged_peer_upgrade = Some(StagedPeerUpgrade {
            activation,
            prepared,
            program: cand_prog,
            ordinal: next_ordinal,
            old_source: active.source,
            candidate_digest: cand_digest,
            migration: chosen_mig,
        });
        Ok(())
    }

    pub fn commit_staged_peer_upgrade(&mut self) -> Result<(), String> {
        let Some(staged) = self.staged_peer_upgrade.take() else {
            return Ok(());
        };
        let _ = &staged.migration;
        match self.service.store_mut().activate(&staged.activation) {
            ActivationStatus::Activated => {
                self.service.finish_swap(staged.prepared);
                self.state_export = None;
                self.failure_export = None;
                if let Ok((ch, dty, dval, cp, ca)) = prepare_catalogs(
                    &self.protocol,
                    &self.fns,
                    self.service.image(),
                    self.service.service_index(),
                ) {
                    self._catalog_heap = ch;
                    self.descriptor_ty = dty;
                    self.descriptor_val = dval;
                    self.catalog_json_primary = cp;
                    self.catalog_json_admin = ca;
                }
                if let Some(ref mut up) = self.upgrade {
                    up.active_program = Some(staged.program);
                }
                let elapsed = self.now.monotonic_us.saturating_sub(self.started_us);
                self.service.push_event_summary(ServiceEventSummary {
                    number: 0,
                    kind: "upgrade",
                    reason: format!(
                        "accepted ordinal {} from {} to {}; answered 0; dropped 0",
                        staged.ordinal,
                        hex_encode(&staged.old_source),
                        hex_encode(&staged.candidate_digest)
                    ),
                    handler_name: String::new(),
                    wall_us: self.now.wall_us,
                    elapsed_us: elapsed,
                    record_id: 0,
                    record_unavailable: String::new(),
                });
                self.broadcast_list_changed();
                Ok(())
            }
            ActivationStatus::Refused => Err("peer actor store refused activation".to_string()),
            ActivationStatus::Unsafe => Err("peer actor store activation uncertain".to_string()),
        }
    }

    pub fn abort_staged_peer_upgrade(&mut self) {
        self.staged_peer_upgrade = None;
    }

    pub fn stop_accepting(&mut self) {
        self.closing = true;
        self.listener.stop_accepting();
        if let Some(ref mut adm) = self.admin_listener {
            adm.stop_accepting();
        }
        for slot in &mut self.connections {
            if let Some(c) = slot
                && c.phase == ConnPhase::Stream
                && c.stream_queue.is_empty()
            {
                let key = c.key;
                let is_admin = c.admin;
                *slot = None;
                if is_admin {
                    if let Some(ref mut adm) = self.admin_listener {
                        adm.close_connection(key);
                    }
                } else {
                    self.listener.close_connection(key);
                }
            }
        }
    }

    #[must_use]
    pub fn has_connections(&self) -> bool {
        self.connections.iter().any(Option::is_some)
    }

    #[must_use]
    pub fn service_stopped(&self) -> bool {
        self.service.is_stopped()
    }

    #[must_use]
    pub fn store_unsafe(&self) -> bool {
        self.service.store().is_unsafe()
    }

    #[must_use]
    pub fn service(&self) -> &ServiceLoop {
        &self.service
    }

    #[must_use]
    pub fn resolve_external_tool(&self, tool: u32, tool_name: &str) -> Option<u32> {
        let file = self.service.file();
        let tools = &self.service.service_def().tools;
        if let Some(t) = tools.get(tool as usize)
            && file.string(t.name) == tool_name
        {
            return Some(tool);
        }
        tools
            .iter()
            .position(|t| file.string(t.name) == tool_name)
            .map(|idx| idx as u32)
    }

    pub fn dispatch_external_call(
        &mut self,
        tool: u32,
        encoded_args: &[Vec<u8>],
    ) -> crate::service_loop::ToolCallResult {
        self.now = self.listener.now();
        let res = self.service.call_tool(
            tool,
            encoded_args.to_vec(),
            self.now.wall_us,
            self.now.monotonic_us,
        );
        for ev in &res.events {
            (self.event_sink)(ev);
        }
        res
    }

    #[must_use]
    pub fn now_monotonic_us(&self) -> u64 {
        self.listener.now().monotonic_us
    }

    #[cfg(unix)]
    pub fn poll_once(&mut self, until_us: u64) -> Result<(), String> {
        self.poll_once_with_quiesce(until_us, &mut |_| {})
    }

    #[cfg(unix)]
    pub fn poll_once_with_quiesce(
        &mut self,
        until_us: u64,
        drain_external: &mut dyn FnMut(&mut Self),
    ) -> Result<(), String> {
        self.now = self.listener.now();

        if let Ok(events) = self
            .service
            .tick_timers(self.now.monotonic_us, self.now.wall_us)
        {
            for ev in &events {
                (self.event_sink)(ev);
            }
        }

        self.poll_upgrade(drain_external);

        if let Some(ref pin) = self.state_export
            && pin.is_expired(self.now.monotonic_us)
        {
            self.state_export = None;
        }
        if let Some(ref pin) = self.failure_export
            && pin.is_expired(self.now.monotonic_us)
        {
            self.failure_export = None;
        }

        let mut wake = until_us;
        if let Some(t) = self.service.next_timer_deadline_us() {
            wake = wake.min(t);
        }
        if self.upgrade.as_ref().is_some_and(|u| u.job.is_some()) {
            wake = wake.min(self.now.monotonic_us.saturating_add(10_000));
        }

        let mut primary_interests = Vec::new();
        let mut primary_indices = Vec::new();
        let mut admin_interests = Vec::new();
        let mut admin_indices = Vec::new();

        for (idx, slot) in self.connections.iter().enumerate() {
            let Some(c) = slot else {
                continue;
            };
            let events = match c.phase {
                ConnPhase::Headers | ConnPhase::Body => EVENT_READABLE,
                ConnPhase::Continue | ConnPhase::Write => EVENT_WRITABLE,
                ConnPhase::Stream => {
                    if c.stream_queue.is_empty() {
                        EVENT_READABLE
                    } else {
                        EVENT_READABLE | EVENT_WRITABLE
                    }
                }
                ConnPhase::UpgradeWait => EVENT_READABLE,
            };
            if c.admin {
                admin_interests.push(Interest { key: c.key, events });
                admin_indices.push(idx);
            } else {
                primary_interests.push(Interest { key: c.key, events });
                primary_indices.push(idx);
            }
        }

        let primary_req = WaitRequest {
            until_us: wake,
            accept: !self.closing && self.has_free_conn_slot(false),
            interests: primary_interests,
        };
        let admin_req = WaitRequest {
            until_us: wake,
            accept: !self.closing && self.has_free_conn_slot(true),
            interests: admin_interests,
        };

        let (p_ready, a_ready) = match &self.admin_listener {
            Some(adm) => wait_pair(&self.listener, &primary_req, Some((adm, &admin_req)))
                .map_err(|e| format!("poll failed: {e:?}"))?,
            None => wait_pair(&self.listener, &primary_req, None)
                .map_err(|e| format!("poll failed: {e:?}"))?,
        };
        self.now = p_ready.now;

        if p_ready.accept {
            self.accept_ready(false);
        }
        if a_ready.as_ref().is_some_and(|r| r.accept) {
            self.accept_ready(true);
        }

        for (i, &ev) in p_ready.events.iter().enumerate() {
            if ev != 0 {
                let conn_idx = primary_indices[i];
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.drive_connection(conn_idx, ev);
                })) {
                    let msg = crate::panic_payload_message(payload);
                    eprintln!("mo serve: isolated panic on connection {conn_idx}: {msg}");
                    self.close_conn(conn_idx);
                }
            }
        }
        if let Some(ar) = a_ready {
            for (i, &ev) in ar.events.iter().enumerate() {
                if ev != 0 {
                    let conn_idx = admin_indices[i];
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            self.drive_connection(conn_idx, ev);
                        }))
                    {
                        let msg = crate::panic_payload_message(payload);
                        eprintln!("mo serve: isolated panic on admin connection {conn_idx}: {msg}");
                        self.close_conn(conn_idx);
                    }
                }
            }
        }

        let now_us = self.now.monotonic_us;
        for idx in 0..self.connections.len() {
            let expired = self.connections[idx]
                .as_ref()
                .is_some_and(|c| c.phase != ConnPhase::Stream && now_us >= c.deadline_us);
            if expired {
                self.close_conn(idx);
            }
        }

        self.poll_upgrade(drain_external);
        Ok(())
    }

    fn has_free_conn_slot(&self, admin: bool) -> bool {
        let half = MO_LIMIT_MCP_CONNECTIONS as usize;
        let range = if admin { half..2 * half } else { 0..half };
        self.connections[range].iter().any(Option::is_none)
    }

    fn accept_ready(&mut self, admin: bool) {
        let half = MO_LIMIT_MCP_CONNECTIONS as usize;
        let range = if admin { half..2 * half } else { 0..half };
        while let Some(slot_rel) = self.connections[range.clone()]
            .iter()
            .position(Option::is_none)
        {
            let slot_idx = range.start + slot_rel;
            let key = if admin {
                let Some(ref mut adm) = self.admin_listener else {
                    break;
                };
                match adm.accept() {
                    Ok(k) => k,
                    Err(ListenerStatus::Again | ListenerStatus::Full) => break,
                    Err(_) => break,
                }
            } else {
                match self.listener.accept() {
                    Ok(k) => k,
                    Err(ListenerStatus::Again | ListenerStatus::Full) => break,
                    Err(_) => break,
                }
            };
            self.connections[slot_idx] = Some(Connection {
                key,
                admin,
                phase: ConnPhase::Headers,
                deadline_us: self.now.monotonic_us.saturating_add(
                    MO_LIMIT_MCP_HEADER_US + MO_LIMIT_MCP_BODY_US + MO_LIMIT_MCP_WRITE_US,
                ),
                authenticated: false,
                input: Vec::new(),
                body: Vec::new(),
                output: Vec::new(),
                write_offset: 0,
                http_version_header: None,
                body_fixed_remaining: None,
                body_chunked: false,
                chunk_buf: Vec::new(),
                request_id_json: None,
                session_idx: None,
                stream_queue: Vec::new(),
            });
        }
    }

    fn close_conn(&mut self, idx: usize) {
        if let Some(c) = self.connections[idx].take() {
            if let Some(sidx) = c.session_idx
                && let Some(sess) = self.sessions.get_mut(sidx)
                && sess.stream_conn == Some(idx)
            {
                sess.stream_conn = None;
            }
            if let Some(ref mut up) = self.upgrade
                && up.waiting_conn == Some(idx)
            {
                up.waiting_conn = None;
            }
            if c.admin {
                if let Some(ref mut adm) = self.admin_listener {
                    adm.close_connection(c.key);
                }
            } else {
                self.listener.close_connection(c.key);
            }
        }
    }

    fn drive_connection(&mut self, idx: usize, ev: u32) {
        let Some(phase) = self.connections[idx].as_ref().map(|c| c.phase) else {
            return;
        };
        if ev & EVENT_ERROR != 0 && ev & (EVENT_READABLE | EVENT_WRITABLE) == 0 {
            self.close_conn(idx);
            return;
        }
        match phase {
            ConnPhase::Headers => self.read_headers(idx),
            ConnPhase::Continue => self.write_continue(idx),
            ConnPhase::Body => self.read_body(idx),
            ConnPhase::Write => self.write_response(idx),
            ConnPhase::Stream => self.drive_stream(idx, ev),
            ConnPhase::UpgradeWait => {
                if ev & EVENT_READABLE != 0 {
                    let mut probe = [0u8; 1];
                    let res = self.conn_read(idx, &mut probe);
                    if matches!(res, Err(ListenerStatus::Eof | ListenerStatus::Io)) {
                        self.close_conn(idx);
                    }
                }
            }
        }
    }

    fn conn_read(&mut self, idx: usize, buf: &mut [u8]) -> Result<usize, ListenerStatus> {
        let Some(c) = self.connections[idx].as_ref() else {
            return Err(ListenerStatus::Stale);
        };
        let (key, admin) = (c.key, c.admin);
        if admin {
            self.admin_listener
                .as_mut()
                .ok_or(ListenerStatus::Stale)?
                .read(key, buf)
        } else {
            self.listener.read(key, buf)
        }
    }

    fn conn_write(&mut self, idx: usize, buf: &[u8]) -> Result<usize, ListenerStatus> {
        let Some(c) = self.connections[idx].as_ref() else {
            return Err(ListenerStatus::Stale);
        };
        let (key, admin) = (c.key, c.admin);
        if admin {
            self.admin_listener
                .as_mut()
                .ok_or(ListenerStatus::Stale)?
                .write(key, buf)
        } else {
            self.listener.write(key, buf)
        }
    }

    fn open_session(&mut self, admin: bool) -> Option<String> {
        if self.sessions.iter().filter(|s| s.live).count() >= MO_LIMIT_MCP_SESSIONS as usize {
            return None;
        }
        let mut rnd = [0u8; (MO_LIMIT_MCP_SESSION_ID_BYTES / 2) as usize];
        getrandom::fill(&mut rnd).ok()?;
        let id = hex_encode(&rnd);
        let slot = SessionSlot {
            id: id.clone(),
            admin,
            live: true,
            stream_conn: None,
        };
        if let Some(reusable) = self.sessions.iter_mut().find(|s| !s.live) {
            *reusable = slot;
        } else {
            self.sessions.push(slot);
        }
        Some(id)
    }

    fn open_stream(&mut self, idx: usize, sidx: usize) {
        let protocol = Rc::clone(&self.protocol);
        let mut proc = Process::new(
            &protocol,
            Limits::default(),
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::StreamHead),
            Vec::new(),
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let head = match out {
            Outcome::Returned(v) => v.as_text().as_bytes().to_vec(),
            _ => b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n".to_vec(),
        };
        if let Some(sess) = self.sessions.get_mut(sidx)
            && let Some(old_idx) = sess.stream_conn.replace(idx)
        {
            self.close_conn(old_idx);
        }
        if let Some(c) = self.connections[idx].as_mut() {
            c.phase = ConnPhase::Stream;
            c.stream_queue = head;
        }
    }

    fn broadcast_list_changed(&mut self) {
        let protocol = Rc::clone(&self.protocol);
        let mut proc = Process::new(
            &protocol,
            Limits::default(),
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::ListChanged),
            Vec::new(),
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let event_bytes = match out {
            Outcome::Returned(v) => v.as_text().as_bytes().to_vec(),
            _ => b"data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n"
                .to_vec(),
        };
        for slot in &mut self.connections {
            if let Some(c) = slot
                && c.phase == ConnPhase::Stream
                && c.stream_queue.len() + event_bytes.len() <= MO_LIMIT_MCP_STREAM_BYTES as usize
            {
                c.stream_queue.extend_from_slice(&event_bytes);
            }
        }
    }

    fn drive_stream(&mut self, idx: usize, ev: u32) {
        if ev & EVENT_WRITABLE != 0 {
            let chunk = self.connections[idx]
                .as_ref()
                .map(|c| c.stream_queue.clone())
                .unwrap_or_default();
            if !chunk.is_empty() {
                match self.conn_write(idx, &chunk) {
                    Ok(n) => {
                        if let Some(c) = self.connections[idx].as_mut() {
                            c.stream_queue.drain(..n);
                        }
                    }
                    Err(ListenerStatus::Again) => {}
                    Err(_) => {
                        self.close_conn(idx);
                        return;
                    }
                }
            }
        }
        if ev & EVENT_READABLE != 0 {
            let mut buf = [0u8; 64];
            match self.conn_read(idx, &mut buf) {
                Ok(_) | Err(ListenerStatus::Again) => {}
                Err(_) => self.close_conn(idx),
            }
        }
    }

    fn respond_http_text(&mut self, idx: usize, proc: &mut Process<'_>, status: i32, body: &str) {
        if body.len() as u64 > MO_LIMIT_MCP_RESPONSE_BYTES {
            self.fail_http(idx, 413);
            return;
        }
        let Ok(bv) = proc.heap().alloc_text(body.to_string()) else {
            self.fail_http(idx, 500);
            return;
        };
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::Http),
            vec![Value::Int(i64::from(status)), bv],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        match out {
            Outcome::Returned(v) => self.start_write(idx, v.as_text().as_bytes().to_vec()),
            _ => self.fail_http(idx, 500),
        }
    }

    fn fail_http(&mut self, idx: usize, status: i32) {
        let protocol = Rc::clone(&self.protocol);
        let mut proc = Process::new(
            &protocol,
            Limits::default(),
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let Ok(empty) = proc.heap().alloc_text(String::new()) else {
            self.close_conn(idx);
            return;
        };
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::Http),
            vec![Value::Int(i64::from(status)), empty],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let bytes = match out {
            Outcome::Returned(v) => v.as_text().as_bytes().to_vec(),
            _ => {
                format!("HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .into_bytes()
            }
        };
        self.start_write(idx, bytes);
    }

    fn send_fallback(&mut self, idx: usize, error_code: &str, effect: &str) {
        let id_str = self.connections[idx]
            .as_ref()
            .and_then(|c| c.request_id_json.clone())
            .unwrap_or_else(|| "null".to_string());
        let protocol = Rc::clone(&self.protocol);
        let mut proc = Process::new(
            &protocol,
            Limits::default(),
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let (Ok(ev), Ok(efv)) = (
            proc.heap().alloc_text(error_code.to_string()),
            proc.heap().alloc_text(effect.to_string()),
        ) else {
            self.fail_http(idx, 500);
            return;
        };
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::Fallback),
            vec![ev, efv],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let body = match out {
            Outcome::Returned(v) => match v.as_heap_ref().obj() {
                mo_heap::HeapObj::Tuple { fields, .. } if fields.len() == 2 => {
                    format!("{}{}{}", fields[0].as_text(), id_str, fields[1].as_text())
                }
                _ => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":{id_str},\"result\":{{\"isError\":true,\"content\":[{{\"type\":\"text\",\"text\":\"{error_code}\"}}],\"structuredContent\":{{\"error\":{{\"kind\":\"runtime\",\"code\":\"{error_code}\",\"effect\":\"{effect}\"}}}}}}}}"
                ),
            },
            _ => format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id_str},\"result\":{{\"isError\":true,\"content\":[{{\"type\":\"text\",\"text\":\"{error_code}\"}}],\"structuredContent\":{{\"error\":{{\"kind\":\"runtime\",\"code\":\"{error_code}\",\"effect\":\"{effect}\"}}}}}}}}"
            ),
        };
        self.respond_http_text(idx, &mut proc, 200, &body);
    }

    fn start_write(&mut self, idx: usize, bytes: Vec<u8>) {
        if let Some(c) = self.connections[idx].as_mut() {
            c.output = bytes;
            c.write_offset = 0;
            c.phase = ConnPhase::Write;
        }
        self.write_response(idx);
    }

    fn write_response(&mut self, idx: usize) {
        let Some(c) = self.connections[idx].as_ref() else {
            return;
        };
        let rem = c.output[c.write_offset..].to_vec();
        match self.conn_write(idx, &rem) {
            Ok(n) => {
                let done = {
                    let Some(c) = self.connections[idx].as_mut() else {
                        return;
                    };
                    c.write_offset += n;
                    c.write_offset >= c.output.len()
                };
                if done {
                    let Some(c) = self.connections[idx].as_ref() else {
                        return;
                    };
                    let (key, admin) = (c.key, c.admin);
                    if admin {
                        if let Some(ref mut adm) = self.admin_listener {
                            let _ = adm.half_close(key);
                        }
                    } else {
                        let _ = self.listener.half_close(key);
                    }
                    self.close_conn(idx);
                }
            }
            Err(ListenerStatus::Again) => {}
            Err(_) => self.close_conn(idx),
        }
    }

    fn take_rate_token(&mut self, admin: bool) -> bool {
        let b = usize::from(admin);
        let now = self.now.monotonic_us;
        let elapsed = now.saturating_sub(self.rate_at[b]);
        let full = MO_LIMIT_MCP_BURST * 1_000_000;
        self.rate_at[b] = now;
        let added = elapsed.saturating_mul(MO_LIMIT_MCP_RATE);
        self.rate_credit[b] = self.rate_credit[b].saturating_add(added).min(full);
        if self.rate_credit[b] < 1_000_000 {
            return false;
        }
        self.rate_credit[b] -= 1_000_000;
        true
    }
}

fn prepare_catalogs(
    protocol: &Image,
    fns: &ProtocolFunctions,
    service_image: &Image,
    service_idx: u32,
) -> Result<(Heap, u32, Value, Value, Value), String> {
    let mut proc = Process::new(
        protocol,
        Limits {
            heap_size: MO_LIMIT_MCP_CATALOG_MEMORY as usize,
            ..Limits::default()
        },
        HostContext::stdio(Vec::new(), Vec::new()),
    );
    let desc = build_descriptor(
        protocol.file(),
        fns,
        proc.heap(),
        service_image.file(),
        service_idx,
    )
    .ok_or_else(|| "failed to build protocol service descriptor".to_string())?;
    let key = service_image.file().program_checksum ^ (u64::from(service_idx) << 32);
    let key_hex = format!("{key:016x}");
    let key_val = proc
        .heap()
        .alloc_text(key_hex)
        .map_err(|_| "out of memory preparing catalog".to_string())?;

    let prep_fn = &protocol.file().functions[fns.get(Pf::Prepare) as usize];
    let (p_out, _) = proc.call_with_budget(
        fns.get(Pf::Prepare),
        vec![
            desc.value.clone(),
            key_val.clone(),
            Value::Int(MO_LIMIT_MCP_RESPONSE_BYTES as i64),
            Value::Bool(false),
        ],
        MO_LIMIT_MCP_REQUEST_WORK * 4,
    );
    let primary_cat = match p_out {
        Outcome::Returned(v) if v.as_tag() == 1 => {
            choice_field(protocol.file(), prep_fn.result_type, &v, 0)
                .ok_or_else(|| "missing primary catalog".to_string())?
        }
        _ => return Err("McpProto.prepare(false) failed".to_string()),
    };

    let (a_out, _) = proc.call_with_budget(
        fns.get(Pf::Prepare),
        vec![
            desc.value.clone(),
            key_val,
            Value::Int(MO_LIMIT_MCP_RESPONSE_BYTES as i64),
            Value::Bool(true),
        ],
        MO_LIMIT_MCP_REQUEST_WORK * 4,
    );
    let admin_cat = match a_out {
        Outcome::Returned(v) if v.as_tag() == 1 => {
            choice_field(protocol.file(), prep_fn.result_type, &v, 0)
                .ok_or_else(|| "missing admin catalog".to_string())?
        }
        _ => return Err("McpProto.prepare(true) failed".to_string()),
    };

    proc.heap().make_immortal(&desc.value);
    proc.heap().make_immortal(&primary_cat);
    proc.heap().make_immortal(&admin_cat);

    Ok((Heap::new(64), desc.ty, desc.value, primary_cat, admin_cat))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn alloc_byte_list(heap: &Heap, bytes: &[u8]) -> Result<Value, mo_heap::HeapError> {
    let items: VecDeque<Value> = bytes.iter().copied().map(Value::Byte).collect();
    heap.alloc_list(items)
}

fn alloc_text_list(heap: &Heap, strings: &[String]) -> Result<Value, mo_heap::HeapError> {
    let mut items = VecDeque::with_capacity(strings.len());
    for s in strings {
        items.push_back(heap.alloc_text(s.clone())?);
    }
    heap.alloc_list(items)
}

fn extract_span_bytes<'a>(
    file: &BytecodeFile,
    opt_ty: u32,
    opt_val: &Value,
    buf: &'a [u8],
) -> Option<&'a [u8]> {
    let span = choice_field(file, opt_ty, opt_val, 0)?;
    let span_ty = file.types.get(opt_ty).cases[1].fields[0].ty;
    let start = choice_field(file, span_ty, &span, 0)?.as_int();
    let size = choice_field(file, span_ty, &span, 1)?.as_int();
    if start < 0 || size < 0 {
        return None;
    }
    let s = start as usize;
    let n = size as usize;
    buf.get(s..s.checked_add(n)?)
}

fn bounded_view_name(name: &str) -> String {
    if name.len() as u64 > MO_LIMIT_MCP_VIEW_NAME_BYTES {
        "<name unavailable: exceeds inspection byte limit>".to_string()
    } else {
        name.to_string()
    }
}

fn decode_base64_vec(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (ci, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (ci + 1) * 4 == bytes.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' || (b & 0x0f) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return None;
            }
            let c = val(chunk[2])?;
            if (c & 0x03) != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = val(chunk[2])?;
            let d = val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Some(out)
}

fn decode_chunked_incremental(buf: &mut Vec<u8>, out: &mut Vec<u8>) -> Result<bool, i32> {
    let mut chunks = 0u64;
    let mut pos = 0usize;
    loop {
        let Some(rel_crlf) = buf[pos..].windows(2).position(|w| w == b"\r\n") else {
            if buf.len() - pos > MO_LIMIT_MCP_LINE_BYTES as usize {
                return Err(400);
            }
            if pos > 0 {
                buf.drain(..pos);
            }
            return Ok(false);
        };
        let line = &buf[pos..pos + rel_crlf];
        if line.len() > MO_LIMIT_MCP_LINE_BYTES as usize {
            return Err(400);
        }
        let size_part = line.split(|&b| b == b';').next().unwrap_or(&[]);
        let size_str = std::str::from_utf8(size_part).map_err(|_| 400)?;
        let chunk_sz = usize::from_str_radix(size_str.trim(), 16).map_err(|_| 400)?;
        let data_start = pos + rel_crlf + 2;

        if chunk_sz == 0 {
            let tail = &buf[data_start..];
            if tail.starts_with(b"\r\n") {
                buf.clear();
                return Ok(true);
            }
            if let Some(t_end) = tail.windows(4).position(|w| w == b"\r\n\r\n") {
                if t_end > MO_LIMIT_MCP_TRAILER_BYTES as usize {
                    return Err(431);
                }
                let _ = (
                    MO_LIMIT_MCP_TRAILER_FIELDS,
                    MO_LIMIT_MCP_INGRESS_BYTES,
                    MO_LIMIT_EXPORT_SCRATCH,
                    NO_INDEX,
                );
                buf.clear();
                return Ok(true);
            }
            if tail.len() > MO_LIMIT_MCP_TRAILER_BYTES as usize {
                return Err(431);
            }
            if pos > 0 {
                buf.drain(..pos);
            }
            return Ok(false);
        }

        chunks += 1;
        if chunks > MO_LIMIT_MCP_CHUNKS {
            return Err(413);
        }
        if out.len() + chunk_sz > MO_LIMIT_MCP_BODY_BYTES as usize {
            return Err(413);
        }
        if buf.len() < data_start + chunk_sz + 2 {
            if pos > 0 {
                buf.drain(..pos);
            }
            return Ok(false);
        }
        if &buf[data_start + chunk_sz..data_start + chunk_sz + 2] != b"\r\n" {
            return Err(400);
        }
        out.extend_from_slice(&buf[data_start..data_start + chunk_sz]);
        pos = data_start + chunk_sz + 2;
    }
}
