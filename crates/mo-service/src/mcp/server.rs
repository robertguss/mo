use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use mo_bytecode::{FNV_OFFSET, fnv1a};
use mo_def::ErrorCode;
use mo_def::limits::{
    MO_LIMIT_BUNDLE_BYTES, MO_LIMIT_MCP_BODY_BYTES, MO_LIMIT_MCP_BODY_US, MO_LIMIT_MCP_BURST,
    MO_LIMIT_MCP_CONNECTIONS, MO_LIMIT_MCP_ENVELOPE_NODES, MO_LIMIT_MCP_HEADER_BYTES,
    MO_LIMIT_MCP_HEADER_US, MO_LIMIT_MCP_PAYLOAD_NODES, MO_LIMIT_MCP_RATE,
    MO_LIMIT_MCP_RESPONSE_BYTES, MO_LIMIT_MCP_SESSION_ID_BYTES, MO_LIMIT_MCP_SESSIONS,
    MO_LIMIT_MCP_STREAM_BYTES, MO_LIMIT_MCP_STREAMS, MO_LIMIT_MCP_VIEW_BYTES,
    MO_LIMIT_MCP_VIEW_NAME_BYTES, MO_LIMIT_MCP_VIEW_TIMERS, MO_LIMIT_MCP_WRITE_US,
    MO_LIMIT_SERVICE_FAILURE_WINDOW_US, MO_LIMIT_SERVICE_RESTART_WINDOW_US,
    MO_LIMIT_UPGRADE_COMMIT_US, MO_LIMIT_UPGRADE_QUIESCE_US, MO_LIMIT_UPGRADE_SLOT_IDLE_US,
};
use mo_heap::Heap;
use mo_heap::saved::{decode_value, encode_value};

use crate::binary::export::{
    ExportIdentity, ExportPin, create_export_pin, create_failure_export_pin, export_page_bounds,
};
use crate::binary::failure::read_failure_record;
use crate::binary::upload::{UploadPageStatus, UploadStage};
use crate::binary::{hex_decode_exact, hex_encode, push_json_string, sha256_bytes};
use crate::json::JsonValue;
use crate::listener::{
    ConnectionKey, EVENT_ERROR, EVENT_READABLE, EVENT_WRITABLE, Interest, Listener, ListenerStatus,
    ListenerTime, WaitRequest, wait_pair,
};
use crate::service_loop::swap::PreparedSwap;
use crate::service_loop::{ServiceEvent, ServiceEventSummary, ServiceLoop, ServiceStatus};
use crate::store::programs::{ActivationStatus, StoreActivation, StoredProgram};
use crate::store::{StoreRecord, StoreRecordKind};
use crate::upgrade::compile::{CompileJob, CompilePoll};
use crate::upgrade::{
    UpgradeChildren, UpgradeReport, compare_programs, load_service_image_with_hint,
    program_metadata, run_migration_state,
};

use super::codec::{CodecError, case_field, decode_tool_arguments, encode_value_json};
use super::http::{
    BodyBounds, BodyDecoder, BodyPlan, HeaderLimits, HeaderProblem, body_plan, check_authorities,
    find_header_end, http_response, http_session_response, inspect_request, list_changed_sse,
    parse_headers, stream_head, stream_plan,
};
use super::jsonrpc::{
    RpcAction, body_marks, operator_reply_json, receive_request, runtime_error_reply_json,
    tool_reply_json, upgrade_reply_json,
};
use super::schema::{PreparedCatalog, is_result_type};
use super::views::{
    ExportReplyPage, FailureCatalogRow, Observation, Stats, ViewEvent, ViewMessage, ViewTimer,
    admin_catalog, admin_tool_names, extract_export_id, extract_failure_after, extract_failure_id,
    extract_upgrade_args, render_export_error, render_export_reply, render_failures_reply,
    render_observation_view, upgrade_kind,
};

const PROTOCOL_VERSION_TEXT: &str = "0.1.0";

pub trait UpgradeSync: Send + Sync {
    fn prepare(
        &self,
        bundle: &[u8],
        wire: &[u8],
        actor_contexts: &HashMap<String, Vec<u8>>,
        context: &[u8],
        actor: Option<&str>,
        migration: Option<&str>,
    ) -> Result<(), String>;
    fn begin_quiesce(&self, force_purge: bool) -> Result<(), String>;
    fn poll_quiesce(&self) -> Option<Result<(), String>>;
    fn prepare_activation(&self) -> Result<(), String>;
    fn pending_shared_native(&self) -> Option<mo_vm::SharedNativeCode> {
        None
    }
    fn commit(&self) -> Result<(), String>;
    fn poll_commit(&self) -> Option<Result<(), String>> {
        Some(Ok(()))
    }
    fn record_fail_closed(&self, _reason: &str) {}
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
    last_active_us: u64,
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
    decoder: Option<BodyDecoder>,
    leftover: Vec<u8>,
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
    service: ServiceLoop,
    listener: Listener,
    admin_listener: Option<Listener>,
    authorities: Vec<String>,
    admin_authorities: Vec<String>,
    catalog_primary: PreparedCatalog,
    catalog_admin: PreparedCatalog,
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
    split_brain_shutdown: bool,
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
        if !check_authorities(&authorities) {
            return Err("the server configuration was refused".to_string());
        }
        let now = listener.now();
        let (catalog_primary, catalog_admin) =
            prepare_catalogs(service.file(), service.service_index())?;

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
            service,
            listener,
            admin_listener,
            authorities,
            admin_authorities,
            catalog_primary,
            catalog_admin,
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
            split_brain_shutdown: false,
            event_sink,
        })
    }

    #[must_use]
    pub fn native_ptr_id(&self) -> usize {
        self.service.image.shared_native_code().ptr_id()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "peer upgrade staging forwards precompiled wire, actor context, migration, digest, and shared native handle"
    )]
    pub fn stage_peer_upgrade(
        &mut self,
        bundle: &[u8],
        wire: &[u8],
        actor_context: &[u8],
        actor_name: &str,
        migration: Option<&str>,
        build_digest: [u8; 32],
        shared_native: Option<&mo_vm::SharedNativeCode>,
    ) -> Result<(), String> {
        self.staged_peer_upgrade = None;
        let active = self
            .upgrade
            .as_ref()
            .and_then(|u| u.active_program.clone())
            .or_else(|| self.service.store().read_program().ok().flatten())
            .ok_or_else(|| format!("actor `{actor_name}` has no active recorded program"))?;
        let next_ordinal = active.ordinal + 1;
        let old_meta = program_metadata(&active);

        let parsed_ctx = crate::binary::compile_context::read_compile_context(actor_context)
            .ok_or_else(|| {
                format!("peer actor `{actor_name}` compile context failed validation")
            })?;
        let meta_bytes = parsed_ctx
            .metadata
            .as_deref()
            .ok_or_else(|| format!("peer actor `{actor_name}` compile metadata is missing"))?;
        let meta = crate::binary::compile_context::read_compile_metadata(meta_bytes)
            .ok_or_else(|| format!("peer actor `{actor_name}` compile metadata is invalid"))?;
        let module_hint = crate::store_path::resolve_durable_actor_module(bundle, actor_name);
        let (mut cand_image, cand_service) = load_service_image_with_hint(
            wire,
            self.service.limits(),
            Some(actor_name),
            module_hint.as_deref(),
            Some(&meta.schema),
        )?;
        let image_key = cand_image.file().program_checksum ^ (u64::from(cand_service) << 32);
        let cand_digest = sha256_bytes(bundle);
        let mut cand_program = StoredProgram {
            source: cand_digest,
            build: build_digest,
            schema: sha256_bytes(&meta.schema),
            context_digest: parsed_ctx.digest,
            image: image_key,
            ordinal: next_ordinal,
            bundle: bundle.to_vec(),
            context: actor_context.to_vec(),
        };
        let next_meta = program_metadata(&cand_program);

        let check_compat = |mig: Option<&str>| -> Result<UpgradeReport, String> {
            let mut rep = UpgradeReport {
                base: Some(active.source),
                candidate: Some(cand_digest),
                ordinal: active.ordinal,
                head: self.service.sequence(),
                ..UpgradeReport::default()
            };
            if !compare_programs(
                &active,
                old_meta.as_ref(),
                &cand_program,
                next_meta.as_ref(),
                mig,
                &mut rep,
            ) {
                return Err(rep.message);
            }
            Ok(rep)
        };

        let (chosen_mig, mut report) = match migration {
            None => (None, check_compat(None)?),
            Some(m) => match check_compat(None) {
                Ok(rep) => (None, rep),
                Err(_) => {
                    let rep = check_compat(Some(m))?;
                    if let Some((rewritten, digest)) =
                        crate::binary::compile_context::write_compile_context(
                            m,
                            &parsed_ctx.files,
                            Some(meta_bytes),
                        )
                    {
                        cand_program.context = rewritten;
                        cand_program.context_digest = digest;
                    }
                    (Some(m.to_string()), rep)
                }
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
            &cand_image,
            cand_service,
            chosen_mig.as_deref(),
            old_state_type_name,
            self.service.encoded_state(),
            true,
            false,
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
            image: cand_program.image,
            bytes: migrated_bytes.clone(),
        };
        report.activated = true;
        report.ordinal = cand_program.ordinal;
        report.head = head;
        report.message = format!(
            "activated ordinal {} at sequence {}",
            cand_program.ordinal, head
        );
        let report_json = report.to_json(chosen_mig.as_deref());
        let activation = StoreActivation {
            previous: active.clone(),
            candidate: cand_program.clone(),
            previous_state: prev_snap,
            candidate_state: next_snap,
            migration: chosen_mig.clone().unwrap_or_default(),
            report_json,
        };
        if let Some(shared) = shared_native {
            cand_image.attach_shared_native(shared);
        }
        let prepared = self
            .service
            .prepare_swap(
                cand_image,
                cand_service,
                migrated_bytes,
                self.now.monotonic_us,
            )
            .map_err(|_| format!("failed to prepare candidate state for actor `{actor_name}`"))?;
        self.staged_peer_upgrade = Some(StagedPeerUpgrade {
            activation,
            prepared,
            program: cand_program,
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
                if let Ok((cp, ca)) =
                    prepare_catalogs(self.service.file(), self.service.service_index())
                {
                    self.catalog_primary = cp;
                    self.catalog_admin = ca;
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
        for idx in 0..self.connections.len() {
            if self.connections[idx]
                .as_ref()
                .is_some_and(|c| c.phase == ConnPhase::Stream)
            {
                self.close_conn(idx);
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
    pub fn split_brain_shutdown(&self) -> bool {
        self.split_brain_shutdown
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
            if c.phase != ConnPhase::Stream || !c.stream_queue.is_empty() {
                wake = wake.min(c.deadline_us);
            }
            let events = match c.phase {
                ConnPhase::Headers | ConnPhase::Body | ConnPhase::UpgradeWait => EVENT_READABLE,
                ConnPhase::Continue | ConnPhase::Write => EVENT_WRITABLE,
                ConnPhase::Stream => {
                    if c.stream_queue.is_empty() {
                        EVENT_READABLE
                    } else {
                        EVENT_READABLE | EVENT_WRITABLE
                    }
                }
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
            let expired = self.connections[idx].as_ref().is_some_and(|c| {
                (c.phase != ConnPhase::Stream || !c.stream_queue.is_empty())
                    && now_us >= c.deadline_us
            });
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
                deadline_us: self.now.monotonic_us.saturating_add(MO_LIMIT_MCP_HEADER_US),
                authenticated: false,
                input: Vec::new(),
                body: Vec::new(),
                output: Vec::new(),
                write_offset: 0,
                http_version_header: None,
                decoder: None,
                leftover: Vec::new(),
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

    fn read_headers(&mut self, idx: usize) {
        let mut buf = [0u8; 4096];
        loop {
            match self.conn_read(idx, &mut buf) {
                Ok(n) => {
                    let Some(c) = self.connections[idx].as_mut() else {
                        return;
                    };
                    if c.input.len() + n > MO_LIMIT_MCP_HEADER_BYTES as usize + 65_536 {
                        self.fail_http(idx, 431);
                        return;
                    }
                    c.input.extend_from_slice(&buf[..n]);
                    if let Some(hdr_end) = find_header_end(&c.input) {
                        if hdr_end + 4 > MO_LIMIT_MCP_HEADER_BYTES as usize {
                            self.fail_http(idx, 431);
                            return;
                        }
                        self.process_headers(idx, hdr_end + 4);
                        return;
                    }
                    if c.input.len() >= MO_LIMIT_MCP_HEADER_BYTES as usize {
                        self.fail_http(idx, 431);
                        return;
                    }
                }
                Err(ListenerStatus::Again) => return,
                Err(_) => {
                    self.close_conn(idx);
                    return;
                }
            }
        }
    }

    fn process_headers(&mut self, idx: usize, header_len: usize) {
        let Some(c) = self.connections[idx].as_ref() else {
            return;
        };
        let admin = c.admin;
        let head_bytes = c.input[..header_len].to_vec();
        let leftover = c.input[header_len..].to_vec();

        let head = match parse_headers(&head_bytes, HeaderLimits::default()) {
            Ok(h) => h,
            Err(HeaderProblem::TooLarge) => {
                self.fail_http(idx, 431);
                return;
            }
            Err(_) => {
                self.fail_http(idx, 400);
                return;
            }
        };

        let allowed = if admin {
            &self.admin_authorities
        } else {
            &self.authorities
        };
        let access = match inspect_request(&head_bytes, &head, allowed) {
            Ok(a) => a,
            Err(code) => {
                self.fail_http(idx, code);
                return;
            }
        };

        let bearer_slice = access.bearer.map_or(&[][..], |s| s.slice(&head_bytes));
        let authed = if admin {
            true
        } else {
            self.listener.authenticate(bearer_slice)
        };
        if !authed {
            self.fail_http(idx, 401);
            return;
        }

        let mut session_idx = None;
        if let Some(sess_span) = access.session {
            let sid_bytes = sess_span.slice(&head_bytes);
            let found = self
                .sessions
                .iter()
                .position(|s| s.live && s.admin == admin && s.id.as_bytes() == sid_bytes);
            let Some(sidx) = found else {
                self.fail_http(idx, 404);
                return;
            };
            self.sessions[sidx].last_active_us = self.now.monotonic_us;
            session_idx = Some(sidx);
        }

        if let Some(c) = self.connections[idx].as_mut() {
            c.authenticated = true;
            c.session_idx = session_idx;
        }

        if access.delete {
            let Some(sidx) = session_idx else {
                self.fail_http(idx, 400);
                return;
            };
            self.close_session(sidx);
            self.start_write(idx, http_response(204, ""));
            return;
        }

        if access.stream {
            let refused = stream_plan(&head_bytes, &head);
            if refused != 0 {
                self.fail_http(idx, refused);
                return;
            }
            let Some(sidx) = session_idx else {
                self.fail_http(idx, 400);
                return;
            };
            self.open_stream(idx, sidx);
            return;
        }

        let (decoder, send_continue, version_opt) =
            match body_plan(&head_bytes, &head, MO_LIMIT_MCP_BODY_BYTES as usize) {
                BodyPlan::Reject(code) => {
                    self.fail_http(idx, code);
                    return;
                }
                BodyPlan::Fixed {
                    length,
                    send_continue,
                    version,
                } => (BodyDecoder::fixed(length), send_continue, version),
                BodyPlan::Chunked {
                    send_continue,
                    version,
                } => (BodyDecoder::chunked(), send_continue, version),
            };

        let already_complete = decoder.is_complete();
        let now_us = self.now.monotonic_us;
        if let Some(c) = self.connections[idx].as_mut() {
            c.http_version_header = version_opt;
            c.decoder = Some(decoder);
            c.input.clear();
            if send_continue {
                c.output = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
                c.write_offset = 0;
                c.leftover = leftover;
                c.phase = ConnPhase::Continue;
                c.deadline_us = now_us.saturating_add(MO_LIMIT_MCP_WRITE_US);
                return;
            }
            c.phase = ConnPhase::Body;
            c.deadline_us = now_us.saturating_add(MO_LIMIT_MCP_BODY_US);
        }

        if !leftover.is_empty() {
            self.feed_body_bytes(idx, &leftover);
        } else if already_complete {
            self.receive_body(idx);
        }
    }

    fn write_continue(&mut self, idx: usize) {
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
                    let (buffered, already_complete) = {
                        let Some(c) = self.connections[idx].as_mut() else {
                            return;
                        };
                        c.output.clear();
                        c.write_offset = 0;
                        c.phase = ConnPhase::Body;
                        c.deadline_us = self.now.monotonic_us.saturating_add(MO_LIMIT_MCP_BODY_US);
                        let complete = c.decoder.as_ref().is_some_and(BodyDecoder::is_complete);
                        (std::mem::take(&mut c.leftover), complete)
                    };
                    if !buffered.is_empty() {
                        self.feed_body_bytes(idx, &buffered);
                    } else if already_complete {
                        self.receive_body(idx);
                    }
                }
            }
            Err(ListenerStatus::Again) => {}
            Err(_) => self.close_conn(idx),
        }
    }

    fn read_body(&mut self, idx: usize) {
        let mut buf = [0u8; 8192];
        loop {
            match self.conn_read(idx, &mut buf) {
                Ok(n) => {
                    self.feed_body_bytes(idx, &buf[..n]);
                    if self.connections[idx]
                        .as_ref()
                        .is_none_or(|c| c.phase != ConnPhase::Body)
                    {
                        return;
                    }
                }
                Err(ListenerStatus::Again) => return,
                Err(_) => {
                    self.close_conn(idx);
                    return;
                }
            }
        }
    }

    fn feed_body_bytes(&mut self, idx: usize, bytes: &[u8]) {
        let complete = {
            let Some(c) = self.connections[idx].as_mut() else {
                return;
            };
            let Some(ref mut decoder) = c.decoder else {
                self.fail_http(idx, 500);
                return;
            };
            match decoder.feed(bytes, BodyBounds::default(), &mut c.body) {
                Ok(done) => done,
                Err(code) => {
                    self.fail_http(idx, code);
                    return;
                }
            }
        };
        if complete {
            self.receive_body(idx);
        }
    }

    fn receive_body(&mut self, idx: usize) {
        let (body_bytes, version_opt, admin) = {
            let Some(c) = self.connections[idx].as_ref() else {
                return;
            };
            (c.body.clone(), c.http_version_header.clone(), c.admin)
        };

        let Some(marks) = body_marks(&body_bytes) else {
            self.fail_http(idx, 413);
            return;
        };
        if marks >= (MO_LIMIT_MCP_PAYLOAD_NODES + MO_LIMIT_MCP_ENVELOPE_NODES) as usize {
            self.fail_http(idx, 413);
            return;
        }

        let body_text = std::str::from_utf8(&body_bytes).unwrap_or("{");
        let catalog = if admin {
            &self.catalog_admin
        } else {
            &self.catalog_primary
        };
        let action = receive_request(
            body_text,
            version_opt.as_deref(),
            catalog,
            PROTOCOL_VERSION_TEXT,
            admin,
        );

        match action {
            RpcAction::Reply { status, body } => self.respond_http_text(idx, status, &body),
            RpcAction::Session { body } => {
                let Some(sess_id) = self.open_session(admin) else {
                    self.fail_http(idx, 503);
                    return;
                };
                self.start_write(idx, http_session_response(&body, &sess_id));
            }
            RpcAction::Call {
                request,
                tool,
                arguments,
            } => {
                if let Some(c) = self.connections[idx].as_mut() {
                    c.request_id_json = Some(request.id_text);
                }
                if !self.take_rate_token(admin) {
                    self.send_fallback(idx, "rate_limited", "none");
                    return;
                }
                self.dispatch_service_tool(idx, request.id, tool as u32, &arguments);
            }
            RpcAction::Operator {
                request,
                view,
                arguments,
                offset,
            } => {
                if let Some(c) = self.connections[idx].as_mut() {
                    c.request_id_json = Some(request.id_text);
                }
                if !self.take_rate_token(admin) {
                    self.send_fallback(idx, "rate_limited", "none");
                    return;
                }
                let ukind = upgrade_kind(view);
                if ukind != 0 {
                    self.dispatch_upgrade_tool(idx, request.id, ukind, &arguments);
                    return;
                }
                self.dispatch_operator_view(idx, request.id, view, &arguments, offset);
            }
        }
    }

    fn dispatch_service_tool(
        &mut self,
        idx: usize,
        id_val: JsonValue,
        tool_idx: u32,
        args_json: &JsonValue,
    ) {
        let temp_svc_heap = Heap::new(self.service.limits().heap_size);
        let encoded_args = {
            let svc_file = self.service.file();
            let svc_def = self.service.service_def();
            let Some(tool_def) = svc_def.tools.get(tool_idx as usize) else {
                self.send_fallback(idx, "invalid_arguments", "none");
                return;
            };
            let decoded = match decode_tool_arguments(
                svc_file,
                svc_def,
                tool_idx as usize,
                args_json,
                &temp_svc_heap,
            ) {
                Ok(v) => v,
                Err(CodecError::Invalid) => {
                    self.send_fallback(idx, "invalid_arguments", "none");
                    return;
                }
                Err(CodecError::Memory) => {
                    self.send_fallback(idx, "memory_limit", "none");
                    return;
                }
                Err(CodecError::Limit) => {
                    self.send_fallback(idx, "work_limit", "none");
                    return;
                }
            };
            let mut enc_list = Vec::with_capacity(decoded.len());
            for (sv, &aty) in decoded.iter().zip(&tool_def.argument_types) {
                let mut enc = Vec::new();
                if encode_value(&svc_file.types, aty, sv, &mut enc).is_err() {
                    self.send_fallback(idx, "memory_limit", "none");
                    return;
                }
                enc_list.push(enc);
            }
            enc_list
        };

        let res = self.service.call_tool(
            tool_idx,
            encoded_args,
            self.now.wall_us,
            self.now.monotonic_us,
        );
        for ev in &res.events {
            (self.event_sink)(ev);
        }

        let effect = if res.updated { "applied" } else { "none" };
        if res.status != ServiceStatus::Ok {
            let err_code = match res.status {
                ServiceStatus::Stopped => "stopped",
                ServiceStatus::StoreIo => "store_failed",
                ServiceStatus::Memory => "memory_limit",
                ServiceStatus::Full => "busy",
                ServiceStatus::Invalid => "invalid_arguments",
                _ => "handler_failed",
            };
            let eff = if res.status == ServiceStatus::StoreIo {
                "unknown"
            } else {
                effect
            };
            self.send_fallback(idx, err_code, eff);
            return;
        }

        let Some(reply_enc) = res.reply_encoded else {
            self.send_fallback(idx, "internal", effect);
            return;
        };

        let svc_file = self.service.file();
        let svc_def = self.service.service_def();
        let tool_def = &svc_def.tools[tool_idx as usize];
        let mut cur_ty = tool_def.result_type;
        let is_result = is_result_type(svc_file, cur_ty);
        let (failed, cur_val) = if tool_def.read_only {
            let Ok(mut val) = decode_value(&temp_svc_heap, &svc_file.types, cur_ty, &reply_enc)
            else {
                self.send_fallback(idx, "response_limit", effect);
                return;
            };
            let failed = is_result && val.as_tag() == 1;
            if is_result {
                let tag = val.as_tag();
                let Some(inner) = case_field(&svc_file.types, cur_ty, &val, 0) else {
                    self.send_fallback(idx, "internal", effect);
                    return;
                };
                cur_ty = svc_file.types.get(cur_ty).cases[tag as usize].fields[0].ty;
                val = inner;
            }
            (failed, val)
        } else {
            let failed = res.reply_is_error;
            let rdef = svc_file.types.get(cur_ty);
            let Some(pub_ty) = (if is_result {
                if failed {
                    rdef.cases
                        .get(1)
                        .and_then(|c| c.fields.first())
                        .map(|f| f.ty)
                } else {
                    rdef.cases
                        .first()
                        .and_then(|c| c.fields.first())
                        .and_then(|f| svc_file.types.get(f.ty).parameters.get(1).copied())
                }
            } else {
                rdef.parameters.get(1).copied()
            }) else {
                self.send_fallback(idx, "internal", effect);
                return;
            };
            cur_ty = pub_ty;
            let Ok(val) = decode_value(&temp_svc_heap, &svc_file.types, cur_ty, &reply_enc) else {
                self.send_fallback(idx, "response_limit", effect);
                return;
            };
            (failed, val)
        };

        let Ok(json_val) = encode_value_json(&svc_file.types, svc_def, cur_ty, &cur_val) else {
            self.send_fallback(idx, "response_limit", effect);
            return;
        };
        let Some(body_text) = tool_reply_json(
            id_val,
            json_val,
            failed,
            MO_LIMIT_MCP_RESPONSE_BYTES as usize,
        ) else {
            self.send_fallback(idx, "response_limit", effect);
            return;
        };
        self.respond_http_text(idx, 200, &body_text);
    }

    fn dispatch_operator_view(
        &mut self,
        idx: usize,
        id_val: JsonValue,
        view_id: usize,
        args_json: &JsonValue,
        offset: u64,
    ) {
        let mut refused = false;
        let json_opt = if view_id == 7 {
            Some(self.build_export_view(args_json, offset, &mut refused))
        } else if view_id == 8 {
            self.build_failures_view(args_json)
        } else {
            Some(self.build_observation_view(view_id, args_json, offset))
        };
        let Some(json_val) = json_opt else {
            self.send_fallback(idx, "memory_limit", "none");
            return;
        };
        let Some(body_text) = operator_reply_json(
            id_val,
            json_val,
            refused,
            MO_LIMIT_MCP_RESPONSE_BYTES as usize,
        ) else {
            self.send_fallback(idx, "response_limit", "none");
            return;
        };
        let used_scratch = body_text.len().max(self.service.encoded_state().len());
        if used_scratch > self.view_scratch_peak {
            self.view_scratch_peak = used_scratch;
        }
        self.respond_http_text(idx, 200, &body_text);
    }

    fn build_observation_view(
        &self,
        view_id: usize,
        args_json: &JsonValue,
        offset: u64,
    ) -> JsonValue {
        let svc_file = self.service.file();
        let svc_def = self.service.service_def();
        let mod_name = svc_file.string(svc_file.modules[svc_def.module as usize].name);
        let svc_name = bounded_view_name(mod_name);
        let program_num = svc_file.program_checksum.to_string();
        let build_hex = hex_encode(&self.service.build_digest());
        let build_label = self.service.build_label().to_string();

        let (retained_failures, evicted_kinds) = match self.service.store().failure_stats() {
            Ok((c, e)) => (i64::from(c), e),
            Err(_) => (-1i64, 0u64),
        };
        let pinned_export_bytes = self
            .state_export
            .as_ref()
            .map_or(0, |p| p.bytes.len().saturating_add(64))
            + self
                .failure_export
                .as_ref()
                .map_or(0, |p| p.bytes.len().saturating_add(64));

        let elapsed_us = self.now.monotonic_us.saturating_sub(self.started_us);
        let diagnostic_scratch = self
            .view_scratch_peak
            .max(self.service.metrics().diagnostic_scratch_peak)
            .max(self.service.encoded_state().len())
            .max(64);
        let (state_heap, _) = self.service.state_value();
        let heap_used = state_heap.budget().used();
        let heap_peak = state_heap
            .budget()
            .peak()
            .max(self.service.metrics().handler_heap_peak);
        let heap_limit = self.service.limits().heap_size;
        let stack_limit = self.service.limits().stack_size;

        let stats = Stats {
            sequence: self.service.sequence(),
            snapshot: self.service.snapshot_sequence(),
            encoded_sequence: self.service.encoded_sequence(),
            elapsed: elapsed_us.to_string(),
            heap_used,
            heap_peak,
            heap_limit,
            stack: stack_limit,
            encoded_bytes: self.service.encoded_state().len(),
            scratch_peak: diagnostic_scratch,
            failures: self.service.supervisor().failures.len(),
            restarts: self.service.supervisor().restarts.len(),
            running: !self.service.is_stopped(),
            persistent: true,
            failure_window: MO_LIMIT_SERVICE_FAILURE_WINDOW_US,
            restart_window: MO_LIMIT_SERVICE_RESTART_WINDOW_US,
            timer_count: self.service.timers().len(),
            stack_limit,
            pinned_export_bytes,
            retained_failures,
            evicted_kinds: evicted_kinds.to_string(),
        };

        let timer_count = self.service.timers().len();
        let first = (offset as usize).min(timer_count);
        let last = timer_count.min(first + MO_LIMIT_MCP_VIEW_TIMERS as usize);
        let timers = self.service.timers()[first..last]
            .iter()
            .zip(&svc_def.timers[first..last])
            .map(|(slot, def)| ViewTimer {
                name: bounded_view_name(svc_file.function_name(def.function)),
                interval: slot.interval_us.to_string(),
                next: slot.next_due_us.to_string(),
                waiting: false,
            })
            .collect();

        let events = self
            .service
            .event_log()
            .iter()
            .map(|ev| ViewEvent {
                number: ev.number.to_string(),
                kind: ev.kind.to_string(),
                reason: ev.reason.clone(),
                handler: bounded_view_name(&ev.handler_name),
                arrival: ev.wall_us,
                elapsed: ev.elapsed_us.to_string(),
                record: ev.record_id.to_string(),
                unavailable: ev.record_unavailable.clone(),
            })
            .collect();

        let log = self
            .service
            .recent_log()
            .iter()
            .map(|entry| {
                let arg_total: usize = entry.argument_bytes.iter().map(|&n| n as usize).sum();
                ViewMessage {
                    handler: bounded_view_name(&entry.name),
                    timer: entry.timer,
                    arrival: entry.arrival,
                    number: entry.sequence.to_string(),
                    argument_bytes: arg_total,
                    size_available: true,
                }
            })
            .collect();

        let source_hex = self
            .upgrade
            .as_ref()
            .and_then(|u| u.active_program.as_ref())
            .map(|p| hex_encode(&p.source))
            .unwrap_or_default();

        let obs = Observation {
            service_name: svc_name,
            program: program_num,
            build: build_hex,
            build_label,
            stats,
            mailbox: Vec::new(),
            timers,
            events,
            log,
            uptime: elapsed_us.to_string(),
            program_source: source_hex,
        };
        let saved = if view_id == 1 {
            self.service.encoded_state()
        } else {
            &[]
        };
        render_observation_view(
            view_id,
            args_json,
            &obs,
            saved,
            MO_LIMIT_MCP_VIEW_BYTES as usize,
        )
    }

    fn build_export_view(
        &mut self,
        args_json: &JsonValue,
        offset: u64,
        refused: &mut bool,
    ) -> JsonValue {
        let requested_id = extract_export_id(args_json);
        let failure_id = extract_failure_id(args_json);
        let now_us = self.now.monotonic_us;
        let wall_us = self.now.wall_us;
        let mut error = "";

        if requested_id.is_empty() {
            let mut rnd = [0u8; 16];
            if getrandom::fill(&mut rnd).is_err() {
                error = "identity_unavailable";
            } else {
                let id = ExportIdentity {
                    kind: if failure_id == 0 { 1 } else { 2 },
                    id: rnd,
                    build: self.service.build_digest(),
                    label: self.service.build_label().to_string(),
                    service: self.service.service_index(),
                    program: self.service.file().program_checksum,
                    sequence: self.service.sequence(),
                    encoded_sequence: self.service.encoded_sequence(),
                    failure_id,
                    created: wall_us,
                };
                if failure_id != 0 {
                    match self.service.store().failure_get(failure_id) {
                        Ok(Some(f)) => {
                            let mut fid_ident = id;
                            fid_ident.sequence = f.state.sequence;
                            fid_ident.encoded_sequence = f.state.sequence;
                            if let Some(pin) = create_failure_export_pin(
                                &fid_ident,
                                &f.state.bytes,
                                &f.message.bytes,
                                now_us,
                            ) {
                                self.failure_export = Some(pin);
                            } else {
                                error = "failure_unavailable";
                            }
                        }
                        _ => error = "failure_unavailable",
                    }
                } else {
                    let saved = self.service.encoded_state();
                    if let Some(pin) = create_export_pin(&id, saved, now_us) {
                        self.state_export = Some(pin);
                    } else {
                        error = "export_limit";
                    }
                }
            }
        } else {
            let pin_ref = if failure_id == 0 {
                self.state_export.as_ref()
            } else {
                self.failure_export.as_ref()
            };
            match pin_ref {
                None => error = "export_released",
                Some(pin) => {
                    if hex_encode(&pin.id) != requested_id || pin.failure_id != failure_id {
                        error = "export_replaced";
                    }
                }
            }
        }

        if !error.is_empty() {
            *refused = true;
            return render_export_error(error);
        }

        let pin_opt = if failure_id == 0 {
            self.state_export.as_mut()
        } else {
            self.failure_export.as_mut()
        };
        let Some(pin) = pin_opt else {
            *refused = true;
            return render_export_error("export_released");
        };
        let off = offset as usize;
        let Some((len, count)) = export_page_bounds(pin.bytes.len(), off) else {
            *refused = true;
            return render_export_error("invalid_offset");
        };
        let slice = &pin.bytes[off..off + len];
        let hash = fnv1a(FNV_OFFSET, slice);
        let csum_hex = hex_encode(&hash.to_be_bytes());
        let complete = off + len == pin.bytes.len();
        let digest = if complete {
            hex_encode(&pin.digest)
        } else {
            String::new()
        };
        let kind = if failure_id == 0 { "state" } else { "failure" };
        let id_hex = hex_encode(&pin.id);
        let reply = render_export_reply(&ExportReplyPage {
            id: &id_hex,
            sequence: pin.sequence,
            encoded_sequence: pin.encoded_sequence,
            offset: off,
            total: pin.bytes.len(),
            pages: count,
            checksum: &csum_hex,
            digest: &digest,
            kind,
            failure_id,
            page_bytes: slice,
        });
        pin.touched = now_us;
        if complete {
            if failure_id == 0 {
                self.state_export = None;
            } else {
                self.failure_export = None;
            }
        }
        *refused = false;
        reply
    }

    fn build_failures_view(&self, args_json: &JsonValue) -> Option<JsonValue> {
        let after = extract_failure_after(args_json);
        let (entries, omitted) = self.service.store().failure_catalog(after).ok()?;
        let classes = ["defect", "work", "memory", "state_size"];
        let mut rows = Vec::with_capacity(entries.len());
        for f in &entries {
            if let Some(rec) = read_failure_record(&f.message.bytes).filter(|r| r.id == f.id) {
                rows.push(FailureCatalogRow {
                    id: f.id as i64,
                    kind: f.kind.clone(),
                    handler: rec.name,
                    arrival: rec.arrival.to_string(),
                    state_bytes: f.state_bytes.to_string(),
                    message_bytes: f.message.bytes.len().to_string(),
                    signature_version: i64::from(rec.signature_version),
                    class: classes
                        .get(rec.class as usize)
                        .copied()
                        .unwrap_or("defect")
                        .to_string(),
                    reason: rec.reason,
                    limit: rec.limit,
                    limit_value: rec.limit_value.to_string(),
                    function: rec.function.to_string(),
                    file: rec.file.to_string(),
                    start: rec.start.to_string(),
                    end: rec.end.to_string(),
                });
            } else {
                rows.push(FailureCatalogRow {
                    id: 0,
                    kind: format!("record {} unreadable", f.id),
                    handler: String::new(),
                    arrival: String::new(),
                    state_bytes: "0".to_string(),
                    message_bytes: "0".to_string(),
                    signature_version: 0,
                    class: String::new(),
                    reason: String::new(),
                    limit: String::new(),
                    limit_value: String::new(),
                    function: String::new(),
                    file: String::new(),
                    start: String::new(),
                    end: String::new(),
                });
            }
        }
        Some(render_failures_reply(after, &rows, u64::from(omitted)))
    }

    fn dispatch_upgrade_tool(
        &mut self,
        idx: usize,
        id_val: JsonValue,
        kind: u32,
        args_json: &JsonValue,
    ) {
        let args = extract_upgrade_args(args_json);
        let now_us = self.now.monotonic_us;
        let Some(ref mut up) = self.upgrade else {
            let mut r = UpgradeReport::default();
            r.refuse(
                ErrorCode::UpgradeSourceMismatch as u16,
                "upgrade",
                "live upgrades are not enabled on this server",
            );
            self.send_upgrade_report(idx, id_val, &r, None, true);
            return;
        };

        let mut report = UpgradeReport::default();
        if let Some(ref active) = up.active_program {
            report.base = Some(active.source);
            report.ordinal = active.ordinal;
        }
        report.head = self.service.sequence();

        match kind {
            1 => {
                if !report.check_children(up.children) {
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                }
                if up.job.is_some() {
                    report.refuse(
                        ErrorCode::UpgradeBusy as u16,
                        "busy",
                        "another upgrade commit is already in progress",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                }
                let (Some(base), Some(cand), Ok(total)) = (
                    hex_decode_exact::<32>(&args.base),
                    hex_decode_exact::<32>(&args.candidate),
                    args.total.parse::<usize>(),
                ) else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "arguments",
                        "invalid upgrade open arguments",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                };
                report.candidate = Some(cand);
                if total == 0 || total as u64 > MO_LIMIT_BUNDLE_BYTES {
                    report.refuse(
                        ErrorCode::UpgradeBundleSize as u16,
                        "bundle",
                        "candidate bundle size exceeds MO_LIMIT_BUNDLE_BYTES",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                }
                let Some(ref active) = up.active_program else {
                    report.refuse(
                        ErrorCode::UpgradeSourceMismatch as u16,
                        "source",
                        "service has no recorded program; upgrade offline first",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                };
                match report.check_base(&active.source, &base, &cand) {
                    crate::upgrade::BaseCheck::AlreadyActive => {
                        self.send_upgrade_report(idx, id_val, &report, None, false);
                        return;
                    }
                    crate::upgrade::BaseCheck::Proceed => {}
                    crate::upgrade::BaseCheck::StaleBase => {
                        self.send_upgrade_report(idx, id_val, &report, None, true);
                        return;
                    }
                }
                let Some(stage) = UploadStage::open(total) else {
                    report.refuse(
                        ErrorCode::UpgradeBundleSize as u16,
                        "bundle",
                        "candidate bundle size is invalid",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                };
                let mut slot_bytes = [0u8; 16];
                let _ = getrandom::fill(&mut slot_bytes);
                let slot_hex = hex_encode(&slot_bytes);
                let mig = (!args.migration.is_empty()).then(|| args.migration.clone());
                up.slot = Some(slot_hex.clone());
                up.base = base;
                up.candidate = cand;
                up.migration = mig;
                up.stage = Some(stage);
                up.compiled_result = None;
                up.touched_us = now_us;

                let json = format!(
                    "{{\"version\":1,\"status\":\"open\",\"slot\":\"{slot_hex}\",\"base_source\":\"{}\",\"candidate_source\":\"{}\",\"total\":\"{total}\"}}",
                    hex_encode(&base),
                    hex_encode(&cand)
                );
                let text = format!("upgrade upload slot {slot_hex} opened ({total} bytes)");
                self.send_upgrade_raw(idx, id_val, &json, &text, false);
            }
            2 => {
                if up.slot.as_deref() != Some(args.slot.as_str()) {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "unknown or expired upgrade upload slot",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                }
                let (Ok(offset), Some(data)) =
                    (args.offset.parse::<usize>(), decode_base64_vec(&args.bytes))
                else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "page",
                        "invalid upgrade page offset or bytes",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                };
                let Some(ref mut stage) = up.stage else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "upload slot has no active stage",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                };
                match stage.push_page(offset, &data) {
                    UploadPageStatus::Accepted | UploadPageStatus::Duplicate => {
                        up.touched_us = now_us;
                        let recvd = stage.received();
                        let total = stage.expected_total();
                        let complete = stage.is_complete();
                        if complete && up.job.is_none() && up.compiled_result.is_none() {
                            let bundle = stage.bytes().to_vec();
                            if sha256_bytes(&bundle) == up.candidate
                                && let Some(ref active) = up.active_program
                            {
                                let old_bundle =
                                    up.migration.as_ref().map(|_| active.bundle.as_slice());
                                let confine = up.children == UpgradeChildren::Confined;
                                if let Ok(job) = CompileJob::start_for_actor(
                                    &up.executable,
                                    up.library.as_deref(),
                                    bundle,
                                    old_bundle,
                                    up.migration.as_deref(),
                                    Some(active.context.as_slice()),
                                    true,
                                    confine,
                                    self.service.build_digest(),
                                    active.ordinal + 1,
                                    up.actor.as_deref(),
                                ) {
                                    up.job = Some(job);
                                }
                            }
                        }
                        let json = format!(
                            "{{\"version\":1,\"status\":\"accepted\",\"slot\":\"{}\",\"received\":\"{recvd}\",\"total\":\"{total}\",\"complete\":{complete}}}",
                            args.slot
                        );
                        let text = format!("received {recvd}/{total} bytes");
                        self.send_upgrade_raw(idx, id_val, &json, &text, false);
                    }
                    UploadPageStatus::Invalid => {
                        report.refuse(
                            ErrorCode::UpgradeInvalidValue as u16,
                            "page",
                            "upgrade page offset, size, or ordering is invalid",
                        );
                        self.send_upgrade_report(idx, id_val, &report, None, true);
                    }
                }
            }
            3 => {
                if up.slot.as_deref() != Some(args.slot.as_str()) {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "unknown or expired upgrade upload slot",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                }
                if up.waiting_conn.is_some() {
                    report.refuse(
                        ErrorCode::UpgradeBusy as u16,
                        "busy",
                        "upgrade commit is already running",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                }
                let Some(ref stage) = up.stage else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "upload slot is empty",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                };
                if !stage.is_complete() {
                    up.slot = None;
                    up.stage = None;
                    up.migration = None;
                    up.compiled_result = None;
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "bundle",
                        "uploaded candidate bundle is incomplete",
                    );
                    self.send_upgrade_report(idx, id_val, &report, None, true);
                    return;
                }
                let bundle = stage.bytes().to_vec();
                let mig_copy = up.migration.clone();
                let actual_digest = sha256_bytes(&bundle);
                report.candidate = Some(actual_digest);
                if actual_digest != up.candidate {
                    up.slot = None;
                    up.stage = None;
                    up.migration = None;
                    up.compiled_result = None;
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "bundle",
                        "uploaded bundle digest does not match declared candidate digest",
                    );
                    self.send_upgrade_report(idx, id_val, &report, mig_copy.as_deref(), true);
                    return;
                }
                let Some(ref active) = up.active_program else {
                    up.slot = None;
                    up.stage = None;
                    up.migration = None;
                    up.compiled_result = None;
                    report.refuse(
                        ErrorCode::UpgradeSourceMismatch as u16,
                        "source",
                        "no active program recorded",
                    );
                    self.send_upgrade_report(idx, id_val, &report, mig_copy.as_deref(), true);
                    return;
                };
                if active.source != up.base {
                    up.slot = None;
                    up.stage = None;
                    up.migration = None;
                    up.compiled_result = None;
                    let _ = report.check_base(&active.source, &up.base, &up.candidate);
                    self.send_upgrade_report(idx, id_val, &report, mig_copy.as_deref(), true);
                    return;
                }

                if up.job.is_none() && up.compiled_result.is_none() {
                    let old_bundle = up.migration.as_ref().map(|_| active.bundle.as_slice());
                    let confine = up.children == UpgradeChildren::Confined;
                    let job = match CompileJob::start_for_actor(
                        &up.executable,
                        up.library.as_deref(),
                        bundle,
                        old_bundle,
                        up.migration.as_deref(),
                        Some(active.context.as_slice()),
                        true,
                        confine,
                        self.service.build_digest(),
                        active.ordinal + 1,
                        up.actor.as_deref(),
                    ) {
                        Ok(j) => j,
                        Err(msg) => {
                            up.slot = None;
                            up.stage = None;
                            up.migration = None;
                            report.refuse(
                                ErrorCode::UpgradeCompileDiagnostic as u16,
                                "compile",
                                msg,
                            );
                            self.send_upgrade_report(
                                idx,
                                id_val,
                                &report,
                                mig_copy.as_deref(),
                                true,
                            );
                            return;
                        }
                    };
                    up.job = Some(job);
                }

                up.force_purge = args.force_purge;
                up.waiting_conn = Some(idx);
                up.waiting_req_id_json = self.connections[idx]
                    .as_ref()
                    .and_then(|c| c.request_id_json.clone());
                if let Some(c) = self.connections[idx].as_mut() {
                    c.phase = ConnPhase::UpgradeWait;
                    c.deadline_us = now_us.saturating_add(MO_LIMIT_UPGRADE_COMMIT_US);
                }
            }
            _ => self.send_fallback(idx, "invalid_arguments", "none"),
        }
    }

    fn poll_upgrade(&mut self, drain_external: &mut dyn FnMut(&mut Self)) {
        let now_us = self.now.monotonic_us;
        let poll_res = {
            let Some(ref mut up) = self.upgrade else {
                return;
            };
            if up.job.is_none()
                && up.compiled_result.is_none()
                && up.slot.is_some()
                && now_us.saturating_sub(up.touched_us) >= MO_LIMIT_UPGRADE_SLOT_IDLE_US
            {
                up.slot = None;
                up.stage = None;
                up.migration = None;
            }
            if let Some(ref mut job) = up.job {
                match job.poll() {
                    CompilePoll::Running => return,
                    CompilePoll::Finished(res) => {
                        up.job = None;
                        up.compiled_result = Some(*res);
                    }
                }
            }
            if up.waiting_conn.is_none() {
                return;
            }
            let Some(res) = up.compiled_result.take() else {
                return;
            };
            Box::new(res)
        };

        let (
            wait_conn,
            req_id_str,
            migration,
            force_purge,
            active_prog,
            candidate_digest,
            unconfined,
            upgrade_sync,
            upgrade_actor,
        ) = {
            let Some(ref mut up) = self.upgrade else {
                return;
            };
            up.job = None;
            let wc = up.waiting_conn.take();
            let rid = up.waiting_req_id_json.take();
            let mig = up.migration.take();
            let fp = std::mem::take(&mut up.force_purge);
            let act = up.active_program.clone();
            let cand = up.candidate;
            let unc = up.children == UpgradeChildren::Unconfined;
            let sync = up.upgrade_sync.clone();
            let actor = up.actor.clone();
            up.slot = None;
            up.stage = None;
            (wc, rid, mig, fp, act, cand, unc, sync, actor)
        };

        struct UpgradeQuiesceGuard<'a> {
            sync: &'a dyn UpgradeSync,
            active: bool,
        }

        impl<'a> UpgradeQuiesceGuard<'a> {
            fn begin(sync: &'a dyn UpgradeSync, force_purge: bool) -> Result<Self, String> {
                sync.begin_quiesce(force_purge)?;
                Ok(Self { sync, active: true })
            }

            fn commit(mut self) -> Result<(), String> {
                self.active = false;
                self.sync.commit()
            }
        }

        impl Drop for UpgradeQuiesceGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    self.sync.abort();
                }
            }
        }

        let mut report = UpgradeReport {
            unconfined,
            candidate: Some(candidate_digest),
            head: self.service.sequence(),
            ..UpgradeReport::default()
        };
        if let Some(ref act) = active_prog {
            report.base = Some(act.source);
            report.ordinal = act.ordinal;
        }

        let mut activated_prog: Option<StoredProgram> = None;

        match *poll_res {
            Err((code, class, msg)) => {
                report.refuse(code, class, msg);
            }
            Ok(mut cand_img) => {
                let Some(active) = active_prog else {
                    report.refuse(
                        ErrorCode::UpgradeSourceMismatch as u16,
                        "source",
                        "no active program recorded",
                    );
                    self.finish_upgrade_wait(
                        wait_conn,
                        req_id_str.as_deref(),
                        &report,
                        migration.as_deref(),
                    );
                    return;
                };
                let old_meta = program_metadata(&active);
                let next_meta = program_metadata(&cand_img.program);
                if compare_programs(
                    &active,
                    old_meta.as_ref(),
                    &cand_img.program,
                    next_meta.as_ref(),
                    migration.as_deref(),
                    &mut report,
                ) {
                    if let Some(ref sync) = upgrade_sync
                        && let Err(err) = sync.prepare(
                            &cand_img.program.bundle,
                            &cand_img.wire,
                            &cand_img.actor_contexts,
                            &cand_img.program.context,
                            upgrade_actor.as_deref(),
                            migration.as_deref(),
                        )
                    {
                        report.activated = false;
                        report.refuse(
                            ErrorCode::UpgradeSourceMismatch as u16,
                            "program",
                            format!("program hot-swap refused upgrade: {err}"),
                        );
                    }
                    if report.code == 0 {
                        let quiesce_guard = match upgrade_sync.as_ref() {
                            Some(sync) => {
                                match UpgradeQuiesceGuard::begin(sync.as_ref(), force_purge) {
                                    Ok(g) => Some(g),
                                    Err(msg) => {
                                        report.activated = false;
                                        report.refuse(ErrorCode::UpgradeBusy as u16, "busy", msg);
                                        None
                                    }
                                }
                            }
                            None => None,
                        };
                        if report.code == 0
                            && let Some(ref sync) = upgrade_sync
                        {
                            let deadline = std::time::Instant::now()
                                + std::time::Duration::from_micros(MO_LIMIT_UPGRADE_QUIESCE_US);
                            loop {
                                match sync.poll_quiesce() {
                                    Some(Ok(())) => break,
                                    Some(Err(msg)) => {
                                        report.activated = false;
                                        report.refuse(ErrorCode::UpgradeBusy as u16, "busy", msg);
                                        break;
                                    }
                                    None => {
                                        if std::time::Instant::now() >= deadline {
                                            report.activated = false;
                                            report.refuse(
                                                ErrorCode::UpgradeBusy as u16,
                                                "busy",
                                                "timed out waiting for previous code generation to drain",
                                            );
                                            break;
                                        }
                                        drain_external(self);
                                    }
                                }
                            }
                        }
                        let old_state_type_name = self
                            .service
                            .file()
                            .types
                            .get(self.service.service_def().state_type)
                            .name
                            .as_deref();
                        if report.code == 0
                            && let Some(migrated_bytes) = run_migration_state(
                                &cand_img.image,
                                cand_img.service,
                                migration.as_deref(),
                                old_state_type_name,
                                self.service.encoded_state(),
                                true,
                                cand_img.schema_synthesized,
                                &mut report,
                            )
                        {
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
                            let report_json = report.to_json(migration.as_deref());
                            let activation = StoreActivation {
                                previous: active.clone(),
                                candidate: cand_img.program.clone(),
                                previous_state: prev_snap,
                                candidate_state: next_snap,
                                migration: migration.clone().unwrap_or_default(),
                                report_json,
                            };

                            if let Some(shared) = upgrade_sync
                                .as_ref()
                                .and_then(|sync| sync.pending_shared_native())
                            {
                                cand_img.image.attach_shared_native(&shared);
                            }
                            match self.service.prepare_swap(
                                cand_img.image,
                                cand_img.service,
                                migrated_bytes,
                                now_us,
                            ) {
                                Err(_) => {
                                    report.activated = false;
                                    report.refuse(
                                        ErrorCode::UpgradeInvalidValue as u16,
                                        "swap",
                                        "failed to prepare candidate service state",
                                    );
                                }
                                Ok(prepared) => {
                                    let api_ready = upgrade_sync
                                        .as_ref()
                                        .map_or(Ok(()), |sync| sync.prepare_activation());
                                    if let Err(reason) = api_ready {
                                        report.activated = false;
                                        report.refuse(
                                            ErrorCode::UpgradeSourceMismatch as u16,
                                            "program",
                                            format!("program hot-swap refused upgrade: {reason}"),
                                        );
                                    } else {
                                        match self.service.store_mut().activate(&activation) {
                                            ActivationStatus::Activated => {
                                                self.service.finish_swap(prepared);
                                                self.state_export = None;
                                                self.failure_export = None;
                                                if let Ok((cp, ca)) = prepare_catalogs(
                                                    self.service.file(),
                                                    self.service.service_index(),
                                                ) {
                                                    self.catalog_primary = cp;
                                                    self.catalog_admin = ca;
                                                }
                                                let commit_result: Result<
                                                    (),
                                                    (u16, &'static str, String),
                                                > = match quiesce_guard {
                                                    Some(guard) => match guard.commit() {
                                                        Err(msg) => Err((
                                                            ErrorCode::UpgradeSourceMismatch as u16,
                                                            "store",
                                                            msg,
                                                        )),
                                                        Ok(()) => match upgrade_sync.as_ref() {
                                                            Some(sync) => {
                                                                let deadline =
                                                                    std::time::Instant::now()
                                                                        + std::time::Duration::from_micros(
                                                                            MO_LIMIT_UPGRADE_QUIESCE_US,
                                                                        );
                                                                loop {
                                                                    match sync.poll_commit() {
                                                                        Some(Ok(())) => {
                                                                            break Ok(());
                                                                        }
                                                                        Some(Err(msg)) => {
                                                                            break Err((
                                                                                ErrorCode::UpgradeSourceMismatch as u16,
                                                                                "program",
                                                                                msg,
                                                                            ));
                                                                        }
                                                                        None => {
                                                                            if std::time::Instant::now()
                                                                                >= deadline
                                                                            {
                                                                                let msg = "timed out waiting for new code generation to activate; shutting down fail-closed to prevent split-brain; re-run `mo serve <source> --data <dir> --upgrade` to converge".to_string();
                                                                                sync.record_fail_closed(&msg);
                                                                                break Err((
                                                                                    ErrorCode::UpgradeBusy as u16,
                                                                                    "program",
                                                                                    msg,
                                                                                ));
                                                                            }
                                                                            drain_external(self);
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            None => Ok(()),
                                                        },
                                                    },
                                                    None => Ok(()),
                                                };
                                                match commit_result {
                                                    Ok(()) => {
                                                        activated_prog =
                                                            Some(cand_img.program.clone());
                                                        let elapsed =
                                                            now_us.saturating_sub(self.started_us);
                                                        self.service.push_event_summary(
                                                            ServiceEventSummary {
                                                                number: 0,
                                                                kind: "upgrade",
                                                                reason: format!(
                                                                    "accepted ordinal {} from {} to {}; answered 0; dropped 0",
                                                                    report.ordinal,
                                                                    hex_encode(&active.source),
                                                                    hex_encode(&candidate_digest)
                                                                ),
                                                                handler_name: String::new(),
                                                                wall_us: self.now.wall_us,
                                                                elapsed_us: elapsed,
                                                                record_id: 0,
                                                                record_unavailable: String::new(),
                                                            },
                                                        );
                                                        self.broadcast_list_changed();
                                                    }
                                                    Err((code, class, msg)) => {
                                                        report.activated = false;
                                                        report.refuse(code, class, msg);
                                                        self.split_brain_shutdown = true;
                                                    }
                                                }
                                            }
                                            ActivationStatus::Refused => {
                                                report.activated = false;
                                                report.refuse(
                                                    ErrorCode::UpgradeSourceMismatch as u16,
                                                    "store",
                                                    "store refused activation transaction",
                                                );
                                            }
                                            ActivationStatus::Unsafe => {
                                                report.activated = false;
                                                report.refuse(
                                                    ErrorCode::UpgradeSourceMismatch as u16,
                                                    "store",
                                                    "store activation commit outcome is uncertain",
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(new_prog) = activated_prog
            && let Some(ref mut up) = self.upgrade
        {
            up.active_program = Some(new_prog);
        }

        self.finish_upgrade_wait(
            wait_conn,
            req_id_str.as_deref(),
            &report,
            migration.as_deref(),
        );
    }

    fn finish_upgrade_wait(
        &mut self,
        wait_conn: Option<usize>,
        req_id_str: Option<&str>,
        report: &UpgradeReport,
        migration: Option<&str>,
    ) {
        let Some(idx) = wait_conn else {
            return;
        };
        if self.connections[idx].is_none() {
            return;
        }
        let json = report.to_json(migration);
        let text = report.to_text();
        let refused = report.code != 0;
        let id_raw = req_id_str.unwrap_or("1");
        let mut rpc = String::with_capacity(json.len() + text.len() + 256);
        rpc.push_str("{\"jsonrpc\":\"2.0\",\"id\":");
        rpc.push_str(id_raw);
        rpc.push_str(",\"result\":{\"content\":[{\"type\":\"text\",\"text\":");
        push_json_string(&mut rpc, text.trim_end_matches('\n'));
        rpc.push_str("}],\"structuredContent\":");
        rpc.push_str(&json);
        rpc.push_str(",\"isError\":");
        rpc.push_str(if refused { "true" } else { "false" });
        rpc.push_str("}}");
        if rpc.len() as u64 > MO_LIMIT_MCP_RESPONSE_BYTES {
            self.send_fallback(idx, "response_limit", "none");
        } else {
            self.start_write(idx, http_response(200, &rpc));
        }
    }

    fn send_upgrade_report(
        &mut self,
        idx: usize,
        id_val: JsonValue,
        report: &UpgradeReport,
        migration: Option<&str>,
        refused: bool,
    ) {
        let json = report.to_json(migration);
        let text = report.to_text();
        self.send_upgrade_raw(idx, id_val, &json, text.trim_end_matches('\n'), refused);
    }

    fn send_upgrade_raw(
        &mut self,
        idx: usize,
        id_val: JsonValue,
        json: &str,
        text: &str,
        refused: bool,
    ) {
        match upgrade_reply_json(
            id_val,
            json,
            text,
            refused,
            MO_LIMIT_MCP_RESPONSE_BYTES as usize,
        ) {
            Some(body) => self.respond_http_text(idx, 200, &body),
            None => self.send_fallback(idx, "response_limit", "none"),
        }
    }

    fn close_session(&mut self, sidx: usize) {
        let stream_conn = if let Some(sess) = self.sessions.get_mut(sidx) {
            sess.live = false;
            sess.stream_conn.take()
        } else {
            None
        };
        if let Some(cidx) = stream_conn {
            self.close_conn(cidx);
        }
    }

    fn evict_oldest_idle_session(&mut self) -> Option<usize> {
        let mut victim: Option<(usize, u64)> = None;
        for (sidx, sess) in self.sessions.iter().enumerate() {
            if !sess.live || sess.stream_conn.is_some() {
                continue;
            }
            let in_use = self
                .connections
                .iter()
                .any(|slot| slot.as_ref().is_some_and(|c| c.session_idx == Some(sidx)));
            if in_use {
                continue;
            }
            if victim.is_none_or(|(_, best_ts)| sess.last_active_us < best_ts) {
                victim = Some((sidx, sess.last_active_us));
            }
        }
        if let Some((sidx, _)) = victim {
            self.sessions[sidx].live = false;
            Some(sidx)
        } else {
            None
        }
    }

    fn open_session(&mut self, admin: bool) -> Option<String> {
        let live_count = self.sessions.iter().filter(|s| s.live).count();
        if live_count >= MO_LIMIT_MCP_SESSIONS as usize
            && self.evict_oldest_idle_session().is_none()
        {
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
            last_active_us: self.now.monotonic_us,
        };
        if let Some(reusable) = self.sessions.iter_mut().find(|s| !s.live) {
            *reusable = slot;
        } else {
            self.sessions.push(slot);
        }
        Some(id)
    }

    fn open_stream(&mut self, idx: usize, sidx: usize) {
        let is_admin = self.connections[idx].as_ref().is_some_and(|c| c.admin);
        let replacing = self
            .sessions
            .get(sidx)
            .and_then(|s| s.stream_conn)
            .is_some();
        if !replacing {
            let live_streams = self
                .connections
                .iter()
                .filter(|slot| {
                    slot.as_ref()
                        .is_some_and(|c| c.phase == ConnPhase::Stream && c.admin == is_admin)
                })
                .count();
            if live_streams >= MO_LIMIT_MCP_STREAMS as usize {
                self.fail_http(idx, 503);
                return;
            }
        }
        if let Some(sess) = self.sessions.get_mut(sidx)
            && let Some(old_idx) = sess.stream_conn.replace(idx)
        {
            self.close_conn(old_idx);
        }
        let now_us = self.now.monotonic_us;
        if let Some(c) = self.connections[idx].as_mut() {
            c.phase = ConnPhase::Stream;
            c.stream_queue = stream_head().to_vec();
            c.deadline_us = now_us.saturating_add(MO_LIMIT_MCP_WRITE_US);
        }
    }

    fn broadcast_list_changed(&mut self) {
        let event_bytes = list_changed_sse();
        let now_us = self.now.monotonic_us;
        for slot in &mut self.connections {
            if let Some(c) = slot
                && c.phase == ConnPhase::Stream
                && c.stream_queue.len() + event_bytes.len() <= MO_LIMIT_MCP_STREAM_BYTES as usize
            {
                let was_empty = c.stream_queue.is_empty();
                c.stream_queue.extend_from_slice(event_bytes);
                if was_empty {
                    c.deadline_us = now_us.saturating_add(MO_LIMIT_MCP_WRITE_US);
                }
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
                            if c.stream_queue.is_empty() {
                                c.deadline_us = u64::MAX;
                            }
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

    fn respond_http_text(&mut self, idx: usize, status: i32, body: &str) {
        if body.len() as u64 > MO_LIMIT_MCP_RESPONSE_BYTES {
            self.fail_http(idx, 413);
            return;
        }
        self.start_write(idx, http_response(status, body));
    }

    fn fail_http(&mut self, idx: usize, status: i32) {
        self.start_write(idx, http_response(status, ""));
    }

    fn send_fallback(&mut self, idx: usize, error_code: &str, effect: &str) {
        let id_str = self.connections[idx]
            .as_ref()
            .and_then(|c| c.request_id_json.clone())
            .unwrap_or_else(|| "null".to_string());
        let body = runtime_error_reply_json(&id_str, error_code, effect);
        self.respond_http_text(idx, 200, &body);
    }

    fn start_write(&mut self, idx: usize, bytes: Vec<u8>) {
        let now_us = self.now.monotonic_us;
        if let Some(c) = self.connections[idx].as_mut() {
            c.output = bytes;
            c.write_offset = 0;
            c.phase = ConnPhase::Write;
            c.deadline_us = now_us.saturating_add(MO_LIMIT_MCP_WRITE_US);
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
    file: &mo_bytecode::BytecodeFile,
    service_idx: u32,
) -> Result<(PreparedCatalog, PreparedCatalog), String> {
    let limit = MO_LIMIT_MCP_RESPONSE_BYTES as usize;
    let primary = PreparedCatalog::prepare_service(file, service_idx, limit)
        .ok_or_else(|| "failed to prepare primary MCP tool catalog".to_string())?;
    let admin = PreparedCatalog::prepare_admin(
        file,
        service_idx,
        limit,
        admin_tool_names(),
        admin_catalog(),
    )
    .ok_or_else(|| "failed to prepare admin MCP tool catalog".to_string())?;
    Ok((primary, admin))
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
