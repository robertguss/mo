use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorInspectInfo {
    pub name: String,
    pub descriptor: u32,
    pub durable: bool,
    pub running: bool,
    pub call_count: u64,
    pub state_summary: String,
    pub moldable_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedActorState {
    pub name: String,
    pub schema_bytes: Vec<u8>,
    pub state_bytes: Vec<u8>,
}

enum ActorRuntimeMsg {
    Call {
        descriptor: u32,
        tool: u32,
        encoded_args: Vec<Vec<u8>>,
        reply: SyncSender<ActorCallReply>,
    },
    Inspect {
        reply: SyncSender<Vec<ActorInspectInfo>>,
    },
    ExportStates {
        reply: SyncSender<Vec<ExportedActorState>>,
    },
}

pub struct SharedActorRuntime {
    tx: Mutex<Option<Sender<ActorRuntimeMsg>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SharedActorRuntime {
    pub fn start(
        wire: Arc<Vec<u8>>,
        limits: Limits,
        actor_services: Vec<u32>,
    ) -> Result<Arc<Self>, String> {
        Self::start_with_states(wire, limits, actor_services, Vec::new())
    }

    pub fn start_with_states(
        wire: Arc<Vec<u8>>,
        limits: Limits,
        actor_services: Vec<u32>,
        initial_states: Vec<ExportedActorState>,
    ) -> Result<Arc<Self>, String> {
        let (tx, rx) = mpsc::channel::<ActorRuntimeMsg>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("mo-api-actors".to_string())
            .stack_size(2 << 20)
            .spawn(move || {
                shared_actor_thread_main(
                    &wire,
                    limits,
                    &actor_services,
                    initial_states,
                    rx,
                    ready_tx,
                )
            })
            .map_err(|e| format!("could not start shared actor thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Arc::new(Self {
                tx: Mutex::new(Some(tx)),
                handle: Mutex::new(Some(handle)),
            })),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err("shared actor runtime exited before reporting readiness".to_string())
            }
        }
    }

    pub(super) fn call(
        &self,
        descriptor: u32,
        tool: u32,
        encoded_args: Vec<Vec<u8>>,
    ) -> ActorCallReply {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return ActorCallReply::Down;
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(ActorRuntimeMsg::Call {
                descriptor,
                tool,
                encoded_args,
                reply: reply_tx,
            })
            .is_err()
        {
            return ActorCallReply::Down;
        }
        reply_rx.recv().unwrap_or(ActorCallReply::Down)
    }

    #[must_use]
    pub fn inspect_actors(&self) -> Vec<ActorInspectInfo> {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return Vec::new();
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(ActorRuntimeMsg::Inspect { reply: reply_tx })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv().unwrap_or_default()
    }

    #[must_use]
    pub fn export_states(&self) -> Vec<ExportedActorState> {
        let sender = {
            let guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        let Some(tx) = sender else {
            return Vec::new();
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx
            .send(ActorRuntimeMsg::ExportStates { reply: reply_tx })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv().unwrap_or_default()
    }
}

impl Drop for SharedActorRuntime {
    fn drop(&mut self) {
        {
            let mut guard = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = guard.take();
        }
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(h) = handle
            && h.thread().id() != thread::current().id()
        {
            let _ = h.join();
        }
    }
}

struct SharedActorSlot {
    actor: LiveActorInner,
    name: String,
    durable: bool,
    schema_bytes: Vec<u8>,
    call_count: u64,
}

pub(super) fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(super) fn encode_inspect_view_value(
    types: &mo_bytecode::types::TypeTable,
    ty: u32,
    val: &Value,
    out: &mut String,
) -> bool {
    let t = types.get(ty);
    if t.kind != TypeKind::Choice {
        return false;
    }
    let tag = val.as_tag() as usize;
    let Some(case_def) = t.cases.get(tag) else {
        return false;
    };
    let case_name = case_def.name.as_str();
    let fields: Vec<Value> = match val {
        Value::ChoiceRef { payload, .. } => match payload.obj() {
            HeapObj::CaseBlock { fields, .. } => fields.clone(),
            _ => vec![Value::Ref(payload.clone())],
        },
        _ => Vec::new(),
    };
    match case_name {
        "Summary" if !fields.is_empty() => {
            out.push_str("{\"kind\":\"summary\",\"text\":");
            push_json_escaped(out, fields[0].as_text());
            out.push('}');
            true
        }
        "Table" if fields.len() >= 3 => {
            out.push_str("{\"kind\":\"table\",\"title\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"columns\":[");
            for (i, c) in fields[1].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                push_json_escaped(out, c.as_text());
            }
            out.push_str("],\"rows\":[");
            for (i, r) in fields[2].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push('[');
                for (j, cell) in r.as_list().iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    push_json_escaped(out, cell.as_text());
                }
                out.push(']');
            }
            out.push_str("]}");
            true
        }
        "Tree" if fields.len() >= 2 => {
            let child_list_ty = case_def.fields.get(1).map_or(ty, |f| f.ty);
            let child_ty = types
                .get(child_list_ty)
                .parameters
                .first()
                .copied()
                .unwrap_or(ty);
            out.push_str("{\"kind\":\"tree\",\"label\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"children\":[");
            for (i, ch) in fields[1].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !encode_inspect_view_value(types, child_ty, ch, out) {
                    return false;
                }
            }
            out.push_str("]}");
            true
        }
        "KeyValues" if fields.len() >= 2 => {
            out.push_str("{\"kind\":\"key_values\",\"title\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"entries\":[");
            for (i, entry) in fields[1].as_list().iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let pair_fields = match entry {
                    Value::Ref(h) => match h.obj() {
                        HeapObj::Tuple { fields, .. } => fields.as_slice(),
                        _ => &[],
                    },
                    _ => &[],
                };
                if pair_fields.len() < 2 {
                    return false;
                }
                out.push('[');
                push_json_escaped(out, pair_fields[0].as_text());
                out.push(',');
                push_json_escaped(out, pair_fields[1].as_text());
                out.push(']');
            }
            out.push_str("]}");
            true
        }
        "Diff" if fields.len() >= 2 => {
            out.push_str("{\"kind\":\"diff\",\"before\":");
            push_json_escaped(out, fields[0].as_text());
            out.push_str(",\"after\":");
            push_json_escaped(out, fields[1].as_text());
            out.push('}');
            true
        }
        _ => false,
    }
}

fn eval_actor_moldable_state(
    prog: &ProgramView<'_>,
    descriptor: u32,
    heap: &Heap,
    state: &Value,
) -> Option<String> {
    let file = prog.file;
    let svc = &file.services[descriptor as usize];
    let mod_name = file.string(file.modules[svc.module as usize].name);
    let view_name = format!("{mod_name}.inspect_view");
    let text_name = format!("{mod_name}.inspect");
    let fn_idx = file.functions.iter().enumerate().find_map(|(idx, f)| {
        let nm = file.string(f.name);
        if (nm == view_name || nm == text_name)
            && f.parameters.len() == 1
            && f.parameters[0].ty == svc.state_type
        {
            Some(idx as u32)
        } else {
            None
        }
    })?;
    let fn_def = &file.functions[fn_idx as usize];
    let limits = service_limits();
    let frame_bytes = frame_size_bytes(fn_def.register_types.len());
    if frame_bytes > limits.stack_size {
        return None;
    }
    let mut host = HostContext::stdio(Vec::new(), Vec::new());
    let mut stack = VmStack::with_initial_frame(file, fn_idx, vec![state.clone()], frame_bytes);
    let mut stack_bytes = frame_bytes;
    let mut ctx = ExecCtx {
        #[cfg(feature = "jit")]
        native: None,
        file,
        decoded: prog.decoded,
        heap,
        constants: prog.constants,
        captureless: prog.captureless,
        globals: Globals::ReadOnly(prog.globals),
        limits,
        stack: &mut stack,
        stack_bytes: &mut stack_bytes,
        host: &mut host,
        work_remaining: Some(MO_LIMIT_SERVICE_WORK / 10),
        reductions_left: None,
        can_suspend: false,
        offload_blocking_io: false,
        keep_running: None,
        trace: prog.trace,
        observer: None,
        pause_at_step: None,
        steps_done: 0,
        captured: None,
        inspect_target: None,
        inspected: None,
    };
    let ControlledOutcome::Returned(val) = ctx.run_controlled() else {
        return None;
    };
    let res_ty = fn_def.result_type;
    if file.types.get(res_ty).kind == TypeKind::Text {
        let mut out = String::from("{\"kind\":\"summary\",\"text\":");
        push_json_escaped(&mut out, val.as_text());
        out.push('}');
        return Some(out);
    }
    let mut out = String::new();
    encode_inspect_view_value(&file.types, res_ty, &val, &mut out).then_some(out)
}

#[must_use]
pub fn inspect_actor_state(
    image: &Image,
    service_idx: u32,
    encoded_state: &[u8],
) -> (String, Option<String>) {
    let prog = ProgramView::from_image(image);
    let Some(svc) = prog.file.services.get(service_idx as usize) else {
        return ("<missing>".to_string(), None);
    };
    let heap = Heap::new(service_limits().heap_size);
    let Ok(val) = decode_value(&heap, &prog.file.types, svc.state_type, encoded_state) else {
        return ("<unprintable>".to_string(), None);
    };
    let summary = value_print_bounded(&prog.file.types, svc.state_type, &val, true, 4096)
        .unwrap_or_else(|| "<unprintable>".to_string());
    let moldable = eval_actor_moldable_state(&prog, service_idx, &heap, &val);
    (summary, moldable)
}

fn shared_actor_thread_main(
    wire: &[u8],
    limits: Limits,
    actor_services: &[u32],
    initial_states: Vec<ExportedActorState>,
    rx: Receiver<ActorRuntimeMsg>,
    ready_tx: SyncSender<Result<(), String>>,
) {
    let file = match mo_bytecode::load(wire) {
        Ok(f) => f,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("actor bytecode load failed: {}", e.reason)));
            return;
        }
    };
    let image = match Image::init(file, limits) {
        Ok(img) => img,
        Err(boxed) => {
            let _ = ready_tx.send(Err(format!("actor image init failed: {}", boxed.1.reason)));
            return;
        }
    };
    let prog = ProgramView::from_image(&image);
    let mut actors: HashMap<u32, SharedActorSlot> = HashMap::with_capacity(actor_services.len());
    for &svc_idx in actor_services {
        if actors.contains_key(&svc_idx) {
            continue;
        }
        let mut actor = match LiveActorInner::open(&prog, svc_idx) {
            Ok(a) => a,
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };
        let svc = &prog.file.services[svc_idx as usize];
        let name = prog
            .file
            .string(prog.file.modules[svc.module as usize].name)
            .to_string();
        let durable = crate::is_durable_actor_service(prog.file, svc_idx as usize);
        let mut schema_bytes = Vec::new();
        if write_schema(&prog.file.types, svc.state_type, &mut schema_bytes).is_err() {
            let _ = ready_tx.send(Err(format!("could not encode schema for actor {name}")));
            return;
        }
        let restored_bytes = initial_states
            .iter()
            .find(|s| s.name == name && s.schema_bytes == schema_bytes)
            .map(|s| s.state_bytes.clone());
        if let Some(saved) = restored_bytes
            && let Some(lp) = actor.loop_state.as_mut()
            && let Ok(val) = decode_value(&lp.heap, &prog.file.types, svc.state_type, &saved)
        {
            lp.state = val;
        }
        actors.insert(
            svc_idx,
            SharedActorSlot {
                actor,
                name,
                durable,
                schema_bytes,
                call_count: 0,
            },
        );
    }
    if ready_tx.send(Ok(())).is_err() {
        return;
    }

    while let Ok(msg) = rx.recv() {
        match msg {
            ActorRuntimeMsg::Call {
                descriptor,
                tool,
                encoded_args,
                reply,
            } => {
                let res = match actors.get_mut(&descriptor) {
                    Some(slot) => {
                        let out =
                            handle_shared_actor_call(&prog, &mut slot.actor, tool, &encoded_args);
                        slot.call_count = slot.call_count.saturating_add(1);
                        out
                    }
                    None => ActorCallReply::Other(
                        "Actor call selected mismatched actor descriptor".to_string(),
                    ),
                };
                let _ = reply.send(res);
            }
            ActorRuntimeMsg::Inspect { reply } => {
                let mut keys: Vec<u32> = actors.keys().copied().collect();
                keys.sort_unstable();
                let mut out = Vec::with_capacity(keys.len());
                for desc in keys {
                    if let Some(slot) = actors.get(&desc) {
                        let svc = &prog.file.services[desc as usize];
                        let (running, state_summary) = match slot.actor.loop_state.as_ref() {
                            Some(lp) => (
                                lp.running,
                                value_print_bounded(
                                    &prog.file.types,
                                    svc.state_type,
                                    &lp.state,
                                    true,
                                    4096,
                                )
                                .unwrap_or_else(|| "<unprintable>".to_string()),
                            ),
                            None => (false, "<stopped>".to_string()),
                        };
                        let moldable_json = slot.actor.loop_state.as_ref().and_then(|lp| {
                            eval_actor_moldable_state(&prog, desc, &lp.heap, &lp.state)
                        });
                        out.push(ActorInspectInfo {
                            name: slot.name.clone(),
                            descriptor: desc,
                            durable: slot.durable,
                            running,
                            call_count: slot.call_count,
                            state_summary,
                            moldable_json,
                        });
                    }
                }
                let _ = reply.send(out);
            }
            ActorRuntimeMsg::ExportStates { reply } => {
                let mut keys: Vec<u32> = actors.keys().copied().collect();
                keys.sort_unstable();
                let mut out = Vec::new();
                for desc in keys {
                    if let Some(slot) = actors.get(&desc)
                        && let Some(lp) = slot.actor.loop_state.as_ref()
                        && lp.running
                    {
                        let svc = &prog.file.services[desc as usize];
                        let mut state_bytes = Vec::new();
                        if encode_value(
                            &prog.file.types,
                            svc.state_type,
                            &lp.state,
                            &mut state_bytes,
                        )
                        .is_ok()
                        {
                            out.push(ExportedActorState {
                                name: slot.name.clone(),
                                schema_bytes: slot.schema_bytes.clone(),
                                state_bytes,
                            });
                        }
                    }
                }
                let _ = reply.send(out);
            }
        }
    }
}

fn handle_shared_actor_call(
    prog: &ProgramView<'_>,
    actor: &mut LiveActorInner,
    tool: u32,
    encoded_args: &[Vec<u8>],
) -> ActorCallReply {
    if !actor.is_running() {
        return ActorCallReply::Down;
    }
    actor.drain_pending(prog);
    if !actor.is_running() {
        return ActorCallReply::Down;
    }
    let file = prog.file;
    let service = &file.services[actor.descriptor as usize];
    let handler = &service.tools[tool as usize];
    let mut copied = Vec::with_capacity(handler.argument_types.len());
    let Some(lp) = actor.loop_state.as_ref() else {
        return ActorCallReply::Down;
    };
    for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
        match decode_value(&lp.heap, &file.types, arg_ty, &encoded_args[i]) {
            Ok(v) => copied.push(v),
            Err(e) => {
                return ActorCallReply::CopyInFailed {
                    arg_idx: i,
                    refusal: e.refusal_message(),
                };
            }
        }
    }
    match execute_actor_tool(prog, actor, tool, &copied) {
        RawActorReply::Ok { value, result_type } => {
            let mut bytes = Vec::new();
            match encode_value(&file.types, result_type, &value, &mut bytes) {
                Ok(()) => ActorCallReply::Ok { bytes, result_type },
                Err(e) => ActorCallReply::CopyOutFailed(e.refusal_message()),
            }
        }
        RawActorReply::Down => ActorCallReply::Down,
        RawActorReply::Failed => ActorCallReply::Failed,
        RawActorReply::MemoryExceeded => ActorCallReply::MemoryExceeded,
        RawActorReply::Other(msg) => ActorCallReply::Other(msg),
    }
}
