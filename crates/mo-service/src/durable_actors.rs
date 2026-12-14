use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use mo_def::limits::{MO_CLI_SERVE_TICK_US, MO_LIMIT_UPGRADE_COMMIT_US, MO_SOURCE_STACK_SIZE};
use mo_vm::{ActorBackend, ActorCallReply, ActorInspectInfo, inspect_actor_state};

use crate::listener::{Listener, ListenerInjectHandle};
use crate::protocol::server::{AdminConfig, ProtocolServer, UpgradeSync};
use crate::serve::{
    MO_EXIT_SERVICE_STOPPED, OwnedDurableBundleSpec, open_or_upgrade_durable_service,
};
use crate::service_loop::{ServiceEvent, ServiceStatus, service_status_text};

enum DurableActorMsg {
    Call {
        tool: u32,
        tool_name: String,
        encoded_args: Vec<Vec<u8>>,
        reply: mpsc::SyncSender<ActorCallReply>,
    },
    Inspect {
        reply: mpsc::SyncSender<ActorInspectInfo>,
    },
    StageUpgrade {
        bundle: Vec<u8>,
        context: Vec<u8>,
        migration: Option<String>,
        library: Option<PathBuf>,
        build_digest: [u8; 32],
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

fn handle_actor_msg(
    msg: DurableActorMsg,
    server: &mut ProtocolServer,
    stop_requested: &mut bool,
    actor_name: &str,
    call_count: &AtomicU64,
) {
    match msg {
        DurableActorMsg::Call {
            tool,
            tool_name,
            encoded_args,
            reply,
        } => {
            let Some(resolved_tool) = server.resolve_external_tool(tool, &tool_name) else {
                let _ = reply.send(ActorCallReply::Other(format!(
                    "Actor tool `{tool_name}` is not present in the active generation"
                )));
                return;
            };
            let res = server.dispatch_external_call(resolved_tool, &encoded_args);
            call_count.fetch_add(1, Ordering::Relaxed);
            let out = map_tool_call_reply(server, resolved_tool, res);
            let _ = reply.send(out);
        }
        DurableActorMsg::Inspect { reply } => {
            let svc = server.service();
            let running = !svc.is_stopped();
            let (state_summary, moldable_json) =
                inspect_actor_state(svc.image(), svc.service_index(), svc.encoded_state());
            let info = ActorInspectInfo {
                name: actor_name.to_string(),
                descriptor: svc.service_index(),
                durable: true,
                running,
                call_count: call_count.load(Ordering::Relaxed),
                state_summary,
                moldable_json,
            };
            let _ = reply.send(info);
        }
        DurableActorMsg::StageUpgrade {
            bundle,
            context,
            migration,
            library,
            build_digest,
            reply,
        } => {
            let res = server.stage_peer_upgrade(
                &bundle,
                &context,
                actor_name,
                migration.as_deref(),
                library.as_deref(),
                build_digest,
            );
            let _ = reply.send(res);
        }
        DurableActorMsg::CommitUpgrade { reply } => {
            let res = server.commit_staged_peer_upgrade();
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
    call_count: &AtomicU64,
    wait_timeout: Option<Duration>,
) -> bool {
    let mut processed = 0usize;
    while processed < MAX_ACTOR_BATCH {
        match rx.try_recv() {
            Ok(msg) => {
                handle_actor_msg(msg, server, stop_requested, actor_name, call_count);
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
            Ok(msg) => handle_actor_msg(msg, server, stop_requested, actor_name, call_count),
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
    primary_wake: ListenerInjectHandle,
    admin_inject: Option<ListenerInjectHandle>,
    call_count: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
    exit_code: Arc<AtomicI32>,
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
        let call_count = Arc::new(AtomicU64::new(0));

        let actor_name = cfg.actor_name;
        let module_name = cfg.module_name;
        let db_path = cfg.bundle_spec.db_path.clone();
        let desc = cfg.descriptor;

        let thread_actor_name = actor_name.clone();
        let thread_stopped = Arc::clone(&stopped);
        let thread_exit_code = Arc::clone(&exit_code);
        let thread_call_count = Arc::clone(&call_count);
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
                        &thread_call_count,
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
                            &thread_call_count,
                            Some(Duration::from_micros(500)),
                        );
                    };
                    if let Err(msg) = server.poll_once_with_quiesce(until_us, &mut drain_external) {
                        eprintln!("mo serve: stop: {msg}");
                        thread_exit_code.store(70, Ordering::Relaxed);
                        break;
                    }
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
                    primary_wake,
                    admin_inject,
                    call_count,
                    stopped,
                    exit_code,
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

    #[must_use]
    pub fn inspect(&self) -> ActorInspectInfo {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        if let Some(tx) = sender {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if tx
                .send(DurableActorMsg::Inspect { reply: reply_tx })
                .is_ok()
            {
                self.primary_wake.wake();
                if let Ok(info) = reply_rx.recv_timeout(Duration::from_secs(2)) {
                    return info;
                }
            }
        }
        ActorInspectInfo {
            name: self.actor_name.clone(),
            descriptor: self.descriptor(),
            durable: true,
            running: !self.stopped.load(Ordering::Relaxed),
            call_count: self.call_count.load(Ordering::Relaxed),
            state_summary: "<stopped>".to_string(),
            moldable_json: None,
        }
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
        inj.inject(server_end);
        client_end
            .write_all(req_wire)
            .map_err(|e| format!("bridge write failed: {e}"))?;
        client_end
            .flush()
            .map_err(|e| format!("bridge flush failed: {e}"))?;
        let _ = client_end;
        Ok(client_end)
    }

    pub fn stage_peer_upgrade(
        &self,
        bundle: Vec<u8>,
        context: Vec<u8>,
        migration: Option<String>,
        library: Option<PathBuf>,
        build_digest: [u8; 32],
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
                context,
                migration,
                library,
                build_digest,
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
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(DurableActorMsg::Call {
                tool,
                tool_name: tool_name.to_string(),
                encoded_args,
                reply: reply_tx,
            })
            .is_err()
        {
            return ActorCallReply::Down;
        }
        self.primary_wake.wake();
        reply_rx.recv().unwrap_or(ActorCallReply::Down)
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
