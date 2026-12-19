use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mo_def::limits::{
    MO_CLI_SERVE_TICK_US, MO_LIMIT_ACTOR_CALL_TIMEOUT_MS, MO_LIMIT_SERVICE_MAILBOX,
    MO_LIMIT_SERVICE_MESSAGE_MEMORY, MO_LIMIT_UPGRADE_COMMIT_US, MO_SOURCE_STACK_SIZE,
};
use mo_vm::{ActorBackend, ActorCallReply, ActorReplySink};

use crate::listener::{Listener, ListenerInjectHandle};
use crate::mcp::{AdminConfig, ProtocolServer, UpgradeSync};
use crate::serve::{
    MO_EXIT_SERVICE_STOPPED, OwnedDurableBundleSpec, open_or_upgrade_durable_service,
};
use crate::service_loop::{ServiceEvent, ServiceStatus, service_status_text};

#[derive(Default)]
struct CallAdmission {
    pending_calls: AtomicUsize,
    pending_bytes: AtomicUsize,
}

struct CallPermit {
    admission: Arc<CallAdmission>,
    bytes: usize,
}

impl Drop for CallPermit {
    fn drop(&mut self) {
        self.admission.pending_calls.fetch_sub(1, Ordering::AcqRel);
        self.admission
            .pending_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

impl CallAdmission {
    fn try_acquire(self: &Arc<Self>, bytes: usize) -> Option<CallPermit> {
        let max_calls = MO_LIMIT_SERVICE_MAILBOX as usize;
        let max_bytes = MO_LIMIT_SERVICE_MESSAGE_MEMORY as usize;
        self.pending_calls
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < max_calls).then_some(cur + 1)
            })
            .ok()?;
        let bytes_ok = self
            .pending_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                cur.checked_add(bytes).filter(|&next| next <= max_bytes)
            })
            .is_ok();
        if !bytes_ok {
            self.pending_calls.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(CallPermit {
            admission: Arc::clone(self),
            bytes,
        })
    }
}

fn encoded_args_bytes(args: &[Vec<u8>]) -> usize {
    args.iter()
        .map(Vec::len)
        .fold(0usize, usize::saturating_add)
}

enum DurableActorMsg {
    Call {
        tool: u32,
        tool_name: String,
        encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        reply: ActorReplySink,
        _permit: CallPermit,
    },
    StageUpgrade {
        bundle: Vec<u8>,
        wire: Vec<u8>,
        actor_context: Vec<u8>,
        migration: Option<String>,
        build_digest: [u8; 32],
        shared_native: Option<mo_vm::SharedNativeCode>,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    CommitUpgrade {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    AbortUpgrade {
        reply: mpsc::SyncSender<()>,
    },
    Stop,
}

pub(crate) type ActorCallAbi = Vec<(usize, String, bool, Vec<Vec<u8>>)>;
pub(crate) type ActorToolAbiMap = std::collections::HashMap<String, (bool, bool, Vec<Vec<u8>>)>;

pub(crate) fn actor_call_abi(bc: &mo_bytecode::BytecodeFile, service: u32) -> Option<ActorCallAbi> {
    bc.services
        .get(service as usize)?
        .tools
        .iter()
        .enumerate()
        .filter_map(|(ordinal, tool)| {
            let name = bc.string(tool.name);
            (!name.starts_with('%')).then_some((ordinal, name, tool))
        })
        .map(|(ordinal, name, tool)| {
            let schemas = tool
                .argument_types
                .iter()
                .copied()
                .chain([tool.result_type])
                .map(|ty| {
                    let mut schema = Vec::new();
                    mo_heap::saved::write_schema(&bc.types, ty, &mut schema).ok()?;
                    Some(schema)
                })
                .collect::<Option<Vec<_>>>()?;
            Some((ordinal, name.to_string(), tool.read_only, schemas))
        })
        .collect()
}

fn wire_reply_types(
    bc: &mo_bytecode::BytecodeFile,
    tool: &mo_bytecode::ServiceTool,
) -> Option<(bool, Vec<u32>)> {
    if tool.read_only {
        return Some((false, vec![tool.result_type]));
    }
    let rdef = bc.types.get(tool.result_type);
    if rdef.kind == mo_bytecode::TypeKind::Choice {
        let pair_ty = rdef.cases.first()?.fields.first()?.ty;
        let reply_ty = bc.types.get(pair_ty).parameters.get(1).copied()?;
        let err_ty = rdef.cases.get(1)?.fields.first()?.ty;
        Some((true, vec![reply_ty, err_ty]))
    } else {
        let reply_ty = rdef.parameters.get(1).copied()?;
        Some((false, vec![reply_ty]))
    }
}

pub(crate) fn actor_tool_abi_map(
    bc: &mo_bytecode::BytecodeFile,
    service: u32,
) -> Option<ActorToolAbiMap> {
    let mut out = std::collections::HashMap::new();
    for tool in &bc.services.get(service as usize)?.tools {
        let name = bc.string(tool.name);
        if name.starts_with('%') {
            continue;
        }
        let (is_result_reply, reply_types) = wire_reply_types(bc, tool)?;
        let schemas = tool
            .argument_types
            .iter()
            .copied()
            .chain(reply_types)
            .map(|ty| {
                let mut schema = Vec::new();
                mo_heap::saved::write_schema(&bc.types, ty, &mut schema).ok()?;
                Some(schema)
            })
            .collect::<Option<Vec<_>>>()?;
        out.insert(name.to_string(), (tool.read_only, is_result_reply, schemas));
    }
    Some(out)
}

fn handle_actor_msg(
    msg: DurableActorMsg,
    server: &mut ProtocolServer,
    stop_requested: &mut bool,
    actor_name: &str,
    native_ptr_id: &AtomicUsize,
) {
    match msg {
        DurableActorMsg::Call {
            tool,
            tool_name,
            encoded_args,
            cancel,
            reply,
            _permit,
        } => {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            let Some(resolved_tool) = server.resolve_external_tool(tool, &tool_name) else {
                reply.send(ActorCallReply::Other(format!(
                    "Actor tool `{tool_name}` is not present in the active generation"
                )));
                return;
            };
            let res = server.dispatch_external_call(resolved_tool, &encoded_args);
            let out = map_tool_call_reply(server, resolved_tool, res);
            reply.send(out);
        }
        DurableActorMsg::StageUpgrade {
            bundle,
            wire,
            actor_context,
            migration,
            build_digest,
            shared_native,
            reply,
        } => {
            let res = server.stage_peer_upgrade(
                &bundle,
                &wire,
                &actor_context,
                actor_name,
                migration.as_deref(),
                build_digest,
                shared_native.as_ref(),
            );
            let _ = reply.send(res);
        }
        DurableActorMsg::CommitUpgrade { reply } => {
            let res = server.commit_staged_peer_upgrade();
            native_ptr_id.store(server.native_ptr_id(), Ordering::Release);
            let _ = reply.send(res);
        }
        DurableActorMsg::AbortUpgrade { reply } => {
            server.abort_staged_peer_upgrade();
            let _ = reply.send(());
        }
        DurableActorMsg::Stop => {
            *stop_requested = true;
        }
    }
}

const MAX_ACTOR_BATCH: usize = 8;

fn drain_actor_messages(
    rx: &mpsc::Receiver<DurableActorMsg>,
    server: &mut ProtocolServer,
    stop_requested: &mut bool,
    actor_name: &str,
    native_ptr_id: &AtomicUsize,
    wait_timeout: Option<Duration>,
) -> bool {
    let mut processed = 0usize;
    while processed < MAX_ACTOR_BATCH {
        match rx.try_recv() {
            Ok(msg) => {
                handle_actor_msg(msg, server, stop_requested, actor_name, native_ptr_id);
                processed += 1;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                *stop_requested = true;
                return false;
            }
            Err(mpsc::TryRecvError::Empty) => break,
        }
    }
    if processed == MAX_ACTOR_BATCH {
        return true;
    }
    if let Some(timeout) = wait_timeout {
        match rx.recv_timeout(timeout) {
            Ok(msg) => handle_actor_msg(msg, server, stop_requested, actor_name, native_ptr_id),
            Err(mpsc::RecvTimeoutError::Disconnected) => *stop_requested = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    false
}

pub struct DurableActorStartConfig {
    pub bundle_spec: OwnedDurableBundleSpec,
    pub actor_name: String,
    pub module_name: String,
    pub upgrade_actor_selector: Option<String>,
    pub descriptor: u32,
    pub(crate) actor_call_abi: ActorCallAbi,
    pub authorities: Vec<String>,
    pub admin_listener: Option<Listener>,
    pub upgrade_sync: Option<Arc<dyn UpgradeSync>>,
    pub on_stop_wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct DurableActorHost {
    actor_name: String,
    module_name: String,
    descriptor: AtomicU32,
    owner_thread: thread::ThreadId,
    db_path: PathBuf,
    tx: Mutex<Option<mpsc::Sender<DurableActorMsg>>>,
    call_admission: Arc<CallAdmission>,
    primary_wake: ListenerInjectHandle,
    admin_inject: Option<ListenerInjectHandle>,
    stopped: Arc<AtomicBool>,
    exit_code: Arc<AtomicI32>,
    native_ptr_id: Arc<AtomicUsize>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl DurableActorHost {
    pub fn start(
        cfg: DurableActorStartConfig,
        output: &mut dyn Write,
        errors: &mut dyn Write,
    ) -> Result<Arc<Self>, i32> {
        let (primary_listener, primary_wake) = match Listener::open_headless_with_wake(false) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(
                    errors,
                    "mo serve: could not create actor wakeup listener: {e}"
                );
                return Err(1);
            }
        };
        let (admin_listener, admin_inject) = match cfg.admin_listener {
            Some(l) => (Some(l), None),
            None => match Listener::open_headless_with_wake(true) {
                Ok((l, inj)) => (Some(l), Some(inj)),
                Err(e) => {
                    let _ = writeln!(
                        errors,
                        "mo serve: could not create actor admin bridge listener: {e}"
                    );
                    return Err(1);
                }
            },
        };

        let (tx, rx) = mpsc::channel::<DurableActorMsg>();
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<Result<(Vec<u8>, Vec<u8>), (i32, Vec<u8>, Vec<u8>)>>(1);

        let stopped = Arc::new(AtomicBool::new(false));
        let exit_code = Arc::new(AtomicI32::new(0));
        let native_ptr_id = Arc::new(AtomicUsize::new(0));

        let actor_name = cfg.actor_name;
        let module_name = cfg.module_name;
        let db_path = cfg.bundle_spec.db_path.clone();
        let desc = cfg.descriptor;

        let thread_actor_name = actor_name.clone();
        let thread_stopped = Arc::clone(&stopped);
        let thread_exit_code = Arc::clone(&exit_code);
        let thread_native_ptr_id = Arc::clone(&native_ptr_id);
        let wake_clone = primary_wake.clone();
        let stop_wake = cfg.on_stop_wake;

        let handle = thread::Builder::new()
            .name(format!("mo-actor-{thread_actor_name}"))
            .stack_size(MO_SOURCE_STACK_SIZE as usize)
            .spawn(move || {
                let mut out_buf = Vec::new();
                let mut err_buf = Vec::new();
                let opened = match open_or_upgrade_durable_service(
                    &cfg.bundle_spec.as_input(),
                    &mut |image, _, errors| {
                        let actual = actor_call_abi(image.image.file(), image.service);
                        if actual.as_ref() != Some(&cfg.actor_call_abi) {
                            let _ = writeln!(errors, "mo serve: actor {thread_actor_name} has a different call interface from the running program");
                            return Err(1);
                        }
                        Ok(())
                    },
                    &mut out_buf,
                    &mut err_buf,
                ) {
                    Ok(o) => o,
                    Err(rc) => {
                        let _ = ready_tx.send(Err((rc, out_buf, err_buf)));
                        return;
                    }
                };
                let admin_cfg = admin_listener.map(|listener| AdminConfig {
                    listener,
                    executable: cfg.bundle_spec.executable,
                    library: cfg.bundle_spec.library,
                    children: opened.children,
                    actor: cfg.upgrade_actor_selector,
                    upgrade_sync: cfg.upgrade_sync,
                });
                let event_sink = Box::new(|ev: &ServiceEvent| match ev {
                    ServiceEvent::FailureCaptured {
                        id,
                        handler,
                        reason,
                        defect_text,
                    } => {
                        eprint!("mo serve: failure: {handler}: {reason}\nbug: {defect_text}");
                        if !defect_text.ends_with('\n') {
                            eprintln!();
                        }
                        if *id > 0 {
                            eprintln!("  record: {id}");
                        }
                    }
                    ServiceEvent::Restarted { restarts, reason } => {
                        eprintln!("mo serve: restart: {restarts} of 3: {reason}");
                    }
                    ServiceEvent::Stopped { reason } => {
                        eprintln!("mo serve: stop: {reason}");
                    }
                });

                let mut server = match ProtocolServer::new(
                    opened.service_loop,
                    primary_listener,
                    cfg.authorities,
                    admin_cfg,
                    event_sink,
                ) {
                    Ok(s) => s,
                    Err(msg) => {
                        let _ = writeln!(err_buf, "mo serve: {msg}");
                        let _ = ready_tx.send(Err((1, out_buf, err_buf)));
                        return;
                    }
                };
                thread_native_ptr_id.store(server.native_ptr_id(), Ordering::Release);
                if ready_tx.send(Ok((out_buf, err_buf))).is_err() {
                    return;
                }

                let mut stop_requested = false;
                loop {
                    let more_pending = drain_actor_messages(
                        &rx,
                        &mut server,
                        &mut stop_requested,
                        &thread_actor_name,
                        &thread_native_ptr_id,
                        None,
                    );

                    if stop_requested
                        || server.service_stopped()
                        || server.store_unsafe()
                        || server.split_brain_shutdown()
                    {
                        server.stop_accepting();
                        if !server.has_connections() {
                            break;
                        }
                    }
                    let now_us = server.now_monotonic_us();
                    let until_us = if more_pending {
                        now_us
                    } else {
                        now_us.saturating_add(MO_CLI_SERVE_TICK_US)
                    };
                    let mut drain_external = |srv: &mut ProtocolServer| {
                        let _ = drain_actor_messages(
                            &rx,
                            srv,
                            &mut stop_requested,
                            &thread_actor_name,
                            &thread_native_ptr_id,
                            Some(Duration::from_micros(500)),
                        );
                    };
                    if let Err(msg) = server.poll_once_with_quiesce(until_us, &mut drain_external) {
                        eprintln!("mo serve: stop: {msg}");
                        thread_exit_code.store(70, Ordering::Relaxed);
                        break;
                    }
                    thread_native_ptr_id.store(server.native_ptr_id(), Ordering::Release);
                }

                if server.store_unsafe() || server.split_brain_shutdown() {
                    thread_exit_code
                        .compare_exchange(0, 70, Ordering::Relaxed, Ordering::Relaxed)
                        .ok();
                } else if server.service_stopped() {
                    thread_exit_code
                        .compare_exchange(
                            0,
                            MO_EXIT_SERVICE_STOPPED,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        )
                        .ok();
                }
                thread_stopped.store(true, Ordering::Relaxed);
                drop(wake_clone);
                if let Some(ref w) = stop_wake {
                    w();
                }
            });

        let handle = match handle {
            Ok(h) => h,
            Err(e) => {
                let _ = writeln!(
                    errors,
                    "mo serve: could not start durable actor thread: {e}"
                );
                return Err(1);
            }
        };

        match ready_rx.recv() {
            Ok(Ok((out_buf, err_buf))) => {
                let _ = output.write_all(&out_buf);
                let _ = output.flush();
                let _ = errors.write_all(&err_buf);
                let _ = errors.flush();
                Ok(Arc::new(Self {
                    actor_name,
                    module_name,
                    descriptor: AtomicU32::new(desc),
                    owner_thread: handle.thread().id(),
                    db_path,
                    tx: Mutex::new(Some(tx)),
                    call_admission: Arc::new(CallAdmission::default()),
                    primary_wake,
                    admin_inject,
                    stopped,
                    exit_code,
                    native_ptr_id,
                    handle: Mutex::new(Some(handle)),
                }))
            }
            Ok(Err((rc, out_buf, err_buf))) => {
                let _ = output.write_all(&out_buf);
                let _ = output.flush();
                let _ = errors.write_all(&err_buf);
                let _ = errors.flush();
                let _ = handle.join();
                Err(rc)
            }
            Err(_) => {
                let _ = handle.join();
                let _ = writeln!(
                    errors,
                    "mo serve: durable actor host exited before reporting readiness"
                );
                Err(1)
            }
        }
    }

    #[must_use]
    pub fn actor_name(&self) -> &str {
        &self.actor_name
    }

    #[must_use]
    pub fn module_name(&self) -> &str {
        &self.module_name
    }

    #[must_use]
    pub fn descriptor(&self) -> u32 {
        self.descriptor.load(Ordering::Relaxed)
    }

    pub fn set_descriptor(&self, idx: u32) {
        self.descriptor.store(idx, Ordering::Relaxed);
    }

    #[must_use]
    pub fn db_path(&self) -> &PathBuf {
        &self.db_path
    }

    #[must_use]
    pub fn matches_selector(&self, selector: &str) -> bool {
        self.actor_name == selector
            || self.module_name == selector
            || format!("{}.{}", self.module_name, self.actor_name) == selector
    }

    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        if !self.stopped.load(Ordering::Relaxed) {
            return None;
        }
        let code = self.exit_code.load(Ordering::Relaxed);
        (code != 0).then_some(code)
    }

    pub fn forward_admin_http(&self, req_wire: &[u8]) -> Result<UnixStream, String> {
        if self.stopped.load(Ordering::Relaxed) {
            return Err("durable actor has stopped".to_string());
        }
        let Some(ref inj) = self.admin_inject else {
            return Err("durable actor has no headless admin bridge".to_string());
        };
        let (server_end, mut client_end) =
            UnixStream::pair().map_err(|e| format!("bridge socketpair failed: {e}"))?;
        let _ =
            client_end.set_read_timeout(Some(Duration::from_micros(MO_LIMIT_UPGRADE_COMMIT_US)));
        let _ = client_end.set_write_timeout(Some(Duration::from_secs(10)));
        inj.inject(server_end)
            .map_err(|_| "durable actor admin bridge queue is full".to_string())?;
        client_end
            .write_all(req_wire)
            .map_err(|e| format!("bridge write failed: {e}"))?;
        client_end
            .flush()
            .map_err(|e| format!("bridge flush failed: {e}"))?;
        let _ = client_end;
        Ok(client_end)
    }

    #[must_use]
    pub fn native_ptr_id(&self) -> usize {
        self.native_ptr_id.load(Ordering::Acquire)
    }

    pub fn stage_peer_upgrade(
        &self,
        bundle: Vec<u8>,
        wire: Vec<u8>,
        actor_context: Vec<u8>,
        migration: Option<String>,
        build_digest: [u8; 32],
        shared_native: Option<mo_vm::SharedNativeCode>,
    ) -> Result<(), String> {
        if self.stopped.load(Ordering::Relaxed) {
            return Err(format!("durable actor `{}` has stopped", self.actor_name));
        }
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        }
        .ok_or_else(|| format!("durable actor `{}` channel closed", self.actor_name))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        sender
            .send(DurableActorMsg::StageUpgrade {
                bundle,
                wire,
                actor_context,
                migration,
                build_digest,
                shared_native,
                reply: reply_tx,
            })
            .map_err(|_| format!("durable actor `{}` channel disconnected", self.actor_name))?;
        self.primary_wake.wake();
        reply_rx
            .recv_timeout(Duration::from_micros(MO_LIMIT_UPGRADE_COMMIT_US))
            .map_err(|_| format!("timed out staging upgrade on actor `{}`", self.actor_name))?
    }

    pub fn commit_staged_upgrade(&self) -> Result<(), String> {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        }
        .ok_or_else(|| format!("durable actor `{}` channel closed", self.actor_name))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        sender
            .send(DurableActorMsg::CommitUpgrade { reply: reply_tx })
            .map_err(|_| format!("durable actor `{}` channel disconnected", self.actor_name))?;
        self.primary_wake.wake();
        reply_rx
            .recv_timeout(Duration::from_micros(MO_LIMIT_UPGRADE_COMMIT_US))
            .map_err(|_| {
                format!(
                    "timed out committing upgrade on actor `{}`",
                    self.actor_name
                )
            })?
    }

    pub fn abort_staged_upgrade(&self) {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        if let Some(tx) = sender {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if tx
                .send(DurableActorMsg::AbortUpgrade { reply: reply_tx })
                .is_ok()
            {
                self.primary_wake.wake();
                let _ = reply_rx.recv_timeout(Duration::from_secs(2));
            }
        }
    }

    pub fn shutdown(&self) {
        if let Some(tx) = self
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = tx.send(DurableActorMsg::Stop);
            self.primary_wake.wake();
        }
        if let Some(h) = self
            .handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
    }
}

impl Drop for DurableActorHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl ActorBackend for DurableActorHost {
    fn call(&self, tool: u32, tool_name: &str, encoded_args: Vec<Vec<u8>>) -> ActorCallReply {
        if self.stopped.load(Ordering::Relaxed) || thread::current().id() == self.owner_thread {
            return ActorCallReply::Down;
        }
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return ActorCallReply::Down;
        };
        let Some(permit) = self
            .call_admission
            .try_acquire(encoded_args_bytes(&encoded_args))
        else {
            return ActorCallReply::Other("durable actor mailbox is full".to_string());
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(DurableActorMsg::Call {
                tool,
                tool_name: tool_name.to_string(),
                encoded_args,
                cancel: Arc::clone(&cancel),
                reply: ActorReplySink::Channel(reply_tx),
                _permit: permit,
            })
            .is_err()
        {
            return ActorCallReply::Down;
        }
        self.primary_wake.wake();
        match reply_rx.recv_timeout(Duration::from_millis(MO_LIMIT_ACTOR_CALL_TIMEOUT_MS)) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancel.store(true, Ordering::Release);
                ActorCallReply::Other("durable actor call timed out".to_string())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => ActorCallReply::Down,
        }
    }

    fn call_async(
        &self,
        tool: u32,
        tool_name: &str,
        encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        on_reply: Box<dyn FnOnce(ActorCallReply) + Send + 'static>,
    ) {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        if self.stopped.load(Ordering::Relaxed) || thread::current().id() == self.owner_thread {
            on_reply(ActorCallReply::Down);
            return;
        }
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            on_reply(ActorCallReply::Down);
            return;
        };
        let Some(permit) = self
            .call_admission
            .try_acquire(encoded_args_bytes(&encoded_args))
        else {
            on_reply(ActorCallReply::Other(
                "durable actor mailbox is full".to_string(),
            ));
            return;
        };
        if let Err(mpsc::SendError(DurableActorMsg::Call { reply, .. })) =
            tx.send(DurableActorMsg::Call {
                tool,
                tool_name: tool_name.to_string(),
                encoded_args,
                cancel,
                reply: ActorReplySink::Callback(on_reply),
                _permit: permit,
            })
        {
            reply.send(ActorCallReply::Down);
            return;
        }
        self.primary_wake.wake();
    }

    fn is_running(&self) -> bool {
        !self.stopped.load(Ordering::Relaxed)
    }
}

fn map_tool_call_reply(
    server: &ProtocolServer,
    tool: u32,
    res: crate::service_loop::ToolCallResult,
) -> ActorCallReply {
    match res.status {
        ServiceStatus::Ok => match res.reply_encoded {
            Some(bytes) => {
                let tool_def = server.service().service_def().tools.get(tool as usize);
                if tool_def.is_none_or(|t| t.read_only) {
                    let result_type = tool_def.map_or(0, |t| t.result_type);
                    ActorCallReply::Ok { bytes, result_type }
                } else {
                    ActorCallReply::MutatingReply {
                        is_err: res.reply_is_error,
                        bytes,
                    }
                }
            }
            None => ActorCallReply::Other("Actor call: ok reply missing value".to_string()),
        },
        ServiceStatus::Stopped => ActorCallReply::Down,
        ServiceStatus::Failed | ServiceStatus::Memory => ActorCallReply::Failed,
        other => ActorCallReply::Other(
            res.error_message
                .unwrap_or_else(|| format!("Actor call: {}", service_status_text(other))),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary::bundle::{BundleFile, write_bundle};
    use crate::upgrade::bundle::compile_bundle_for;
    use mo_base::{DiagBag, SourceMap};

    #[test]
    fn durable_actor_call_async_skips_cancelled_queued_mutation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "mo-durable-cancel-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::create_dir_all(&dir);
        let src = r##"module CancelCounter

durable actor Counter
  state Int = 0
  calls slow_read, bump, get
end

fn busy(n: Int) : Int
  var i = 0
  var acc = 0
  while i < n
    acc = (acc + i) % 1000000
    i = i + 1
  end
  acc
end

fn slow_read(s: Int, _t: Time) : Text
  _ = busy(40000)
  "#{s}"
end

fn bump(s: Int, _t: Time) : (Int, Int)
  (s + 1, s + 1)
end

fn get(s: Int, _t: Time) : Text
  "#{s}"
end
"##;
        let (bundle, digest) = write_bundle(
            "main.mo",
            &[BundleFile {
                path: "main.mo".to_string(),
                content: src.as_bytes().to_vec(),
            }],
        )
        .ok_or("write_bundle failed")?;
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let compiled = compile_bundle_for(
            &bundle,
            None,
            None,
            None,
            None,
            [0u8; 32],
            Some("Counter"),
            &mut diags,
            &mut sources,
        )
        .ok_or_else(|| format!("compile_bundle_for failed: {:?}", diags.items()))?;
        let abi = actor_call_abi(compiled.image.file(), 0).ok_or("missing abi")?;
        let db_path = dir.join("counter.sqlite");
        let cfg = DurableActorStartConfig {
            bundle_spec: OwnedDurableBundleSpec {
                engine: mo_vm::Engine::Vm,
                shared_native: None,
                precompiled: None,
                candidate: Some((bundle, digest)),
                initial_context: None,
                actor: Some("Counter".to_string()),
                db_path,
                library: None,
                upgrade: false,
                adopt: false,
                migration: None,
                unconfined: true,
                limits: mo_vm::Limits::default(),
                executable: PathBuf::from("/bin/false"),
                build_digest: [0u8; 32],
                now_monotonic_us: 0,
            },
            actor_name: "Counter".to_string(),
            module_name: "CancelCounter".to_string(),
            upgrade_actor_selector: None,
            descriptor: 0,
            actor_call_abi: abi,
            authorities: Vec::new(),
            admin_listener: None,
            upgrade_sync: None,
            on_stop_wake: None,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let host = DurableActorHost::start(cfg, &mut out, &mut err)
            .map_err(|rc| format!("start failed ({rc}): {}", String::from_utf8_lossy(&err)))?;

        let (slow_tx, slow_rx) = mpsc::sync_channel(1);
        let slow_cancel = Arc::new(AtomicBool::new(false));
        host.call_async(
            0,
            "slow_read",
            Vec::new(),
            slow_cancel,
            Box::new(move |reply| {
                let _ = slow_tx.send(reply);
            }),
        );

        let (bump_tx, bump_rx) = mpsc::sync_channel(1);
        let bump_cancel = Arc::new(AtomicBool::new(false));
        host.call_async(
            1,
            "bump",
            Vec::new(),
            Arc::clone(&bump_cancel),
            Box::new(move |reply| {
                let _ = bump_tx.send(reply);
            }),
        );
        bump_cancel.store(true, Ordering::Release);

        let slow_reply = slow_rx.recv_timeout(Duration::from_secs(10))?;
        assert!(matches!(slow_reply, ActorCallReply::Ok { .. }));
        assert!(bump_rx.try_recv().is_err());

        let get_reply = host.call(2, "get", Vec::new());
        let ActorCallReply::Ok { bytes, .. } = get_reply else {
            return Err("expected Ok from get".into());
        };
        let heap = mo_heap::Heap::new(1024 * 1024);
        let get_ty = compiled.image.file().services[0].tools[2].result_type;
        let val = mo_heap::saved::decode_value(&heap, &compiled.image.file().types, get_ty, &bytes)
            .map_err(|e| e.refusal_message())?;
        assert_eq!(val.as_text(), "0");

        host.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn call_admission_enforces_mailbox_and_memory_caps_and_releases_on_drop() {
        let admission = Arc::new(CallAdmission::default());
        let mut permits = Vec::new();
        for _ in 0..MO_LIMIT_SERVICE_MAILBOX {
            permits.push(admission.try_acquire(16).expect("within mailbox cap"));
        }
        assert!(admission.try_acquire(16).is_none());
        permits.pop();
        let replacement = admission.try_acquire(16).expect("freed slot");
        drop(replacement);
        drop(permits);
        assert_eq!(admission.pending_calls.load(Ordering::Acquire), 0);
        assert_eq!(admission.pending_bytes.load(Ordering::Acquire), 0);

        let big = admission
            .try_acquire(MO_LIMIT_SERVICE_MESSAGE_MEMORY as usize)
            .expect("exact memory cap");
        assert!(admission.try_acquire(1).is_none());
        drop(big);
        assert_eq!(admission.pending_calls.load(Ordering::Acquire), 0);
        assert_eq!(admission.pending_bytes.load(Ordering::Acquire), 0);
    }

    #[test]
    fn mcp_server_evicts_idle_sessions_supports_delete_caps_streams_and_shuts_down_with_stalled_sse()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Read;
        use std::time::Instant;

        let src = r##"module McpBounds

durable actor Counter
  state Int = 0
  calls get
end

fn get(s: Int, _t: Time) : Text
  "#{s}"
end
"##;
        let dir = std::env::temp_dir().join(format!("mo-mcp-bounds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let (bundle, digest) = write_bundle(
            "main.mo",
            &[BundleFile {
                path: "main.mo".to_string(),
                content: src.as_bytes().to_vec(),
            }],
        )
        .ok_or("write_bundle failed")?;
        let mut sources = SourceMap::new();
        let mut diags = DiagBag::new();
        let compiled = compile_bundle_for(
            &bundle,
            None,
            None,
            None,
            None,
            [0u8; 32],
            Some("Counter"),
            &mut diags,
            &mut sources,
        )
        .ok_or_else(|| format!("compile_bundle_for failed: {:?}", diags.items()))?;
        let abi = actor_call_abi(compiled.image.file(), 0).ok_or("missing abi")?;
        let db_path = dir.join("Counter.sqlite");

        let cfg = DurableActorStartConfig {
            bundle_spec: OwnedDurableBundleSpec {
                engine: mo_vm::Engine::Vm,
                shared_native: None,
                precompiled: None,
                candidate: Some((bundle, digest)),
                initial_context: None,
                actor: Some("Counter".to_string()),
                db_path,
                library: None,
                upgrade: false,
                adopt: false,
                migration: None,
                unconfined: true,
                limits: mo_vm::Limits::default(),
                executable: PathBuf::from("/bin/false"),
                build_digest: [0u8; 32],
                now_monotonic_us: 0,
            },
            actor_name: "Counter".to_string(),
            module_name: "McpBounds".to_string(),
            upgrade_actor_selector: None,
            descriptor: 0,
            actor_call_abi: abi,
            authorities: vec!["localhost".to_string()],
            admin_listener: None,
            upgrade_sync: None,
            on_stop_wake: None,
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        let host = DurableActorHost::start(cfg, &mut out, &mut err)
            .map_err(|rc| format!("start failed ({rc}): {}", String::from_utf8_lossy(&err)))?;

        let read_all = |mut stream: UnixStream| -> String {
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        };

        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
        let init_req = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            init_body.len(),
            init_body
        );

        let extract_session = |resp: &str| -> Option<String> {
            resp.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            })
        };

        let mut sessions = Vec::new();
        for _ in 0..(mo_def::limits::MO_LIMIT_MCP_SESSIONS + 4) {
            let resp = read_all(host.forward_admin_http(init_req.as_bytes())?);
            assert!(
                resp.starts_with("HTTP/1.1 200 OK"),
                "unexpected init: {resp}"
            );
            let sid = extract_session(&resp).ok_or("missing session id")?;
            sessions.push(sid);
        }

        let evicted_sid = &sessions[0];
        let evicted_ping = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nMCP-Session-Id: {evicted_sid}\r\nContent-Length: 43\r\n\r\n{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}}"
        );
        let evicted_resp = read_all(host.forward_admin_http(evicted_ping.as_bytes())?);
        assert!(
            evicted_resp.starts_with("HTTP/1.1 404"),
            "expected oldest idle session to be evicted: {evicted_resp}"
        );

        let del_sid = &sessions[sessions.len() - 1];
        let del_req =
            format!("DELETE /mcp HTTP/1.1\r\nHost: localhost\r\nMCP-Session-Id: {del_sid}\r\n\r\n");
        let del_resp = read_all(host.forward_admin_http(del_req.as_bytes())?);
        assert!(
            del_resp.starts_with("HTTP/1.1 204"),
            "expected 204 from DELETE /mcp: {del_resp}"
        );
        let after_del = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nMCP-Session-Id: {del_sid}\r\nContent-Length: 43\r\n\r\n{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}}"
        );
        let after_del_resp = read_all(host.forward_admin_http(after_del.as_bytes())?);
        assert!(
            after_del_resp.starts_with("HTTP/1.1 404"),
            "deleted session must return 404: {after_del_resp}"
        );

        let stream_sessions = &sessions[sessions.len() - 6..sessions.len() - 1];
        let mut open_streams = Vec::new();
        for sid in &stream_sessions[..mo_def::limits::MO_LIMIT_MCP_STREAMS as usize] {
            let get_req = format!(
                "GET /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nMCP-Session-Id: {sid}\r\n\r\n"
            );
            let mut st = host.forward_admin_http(get_req.as_bytes())?;
            let mut head_buf = [0u8; 128];
            let n = st.read(&mut head_buf)?;
            let head = String::from_utf8_lossy(&head_buf[..n]);
            assert!(
                head.starts_with("HTTP/1.1 200 OK"),
                "expected SSE stream 200: {head}"
            );
            open_streams.push(st);
        }

        let fifth_sid = &stream_sessions[mo_def::limits::MO_LIMIT_MCP_STREAMS as usize];
        let fifth_get = format!(
            "GET /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\nMCP-Session-Id: {fifth_sid}\r\n\r\n"
        );
        let fifth_resp = read_all(host.forward_admin_http(fifth_get.as_bytes())?);
        assert!(
            fifth_resp.starts_with("HTTP/1.1 503"),
            "5th SSE stream must fail with 503: {fifth_resp}"
        );

        let post_body = r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#;
        let post_while_streams_full = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAccept: application/json, text/event-stream\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2025-11-25\r\nMCP-Session-Id: {fifth_sid}\r\nContent-Length: {}\r\n\r\n{post_body}",
            post_body.len()
        );
        let post_resp = read_all(host.forward_admin_http(post_while_streams_full.as_bytes())?);
        assert!(
            post_resp.starts_with("HTTP/1.1 200 OK"),
            "POST /mcp must stay responsive when SSE stream slots are full: {post_resp}"
        );

        let shutdown_start = Instant::now();
        host.shutdown();
        assert!(
            shutdown_start.elapsed() < Duration::from_secs(2),
            "shutdown hung with open SSE streams: {:?}",
            shutdown_start.elapsed()
        );
        drop(open_streams);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
