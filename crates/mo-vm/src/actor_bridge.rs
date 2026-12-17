use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;

use mo_bytecode::{BytecodeFile, Capability, TypeKind};
use mo_def::SimOpId;
use mo_def::limits::MO_LIMIT_SAVED_BYTES;
use mo_heap::saved::{decode_value, encode_value};
use mo_heap::{Heap, Value};

use crate::actor_core::LOG_RECORD_HEADER_BYTES;
use crate::actor_sim::SimulationInner;

pub(crate) enum SimHandle {
    Simulation(Box<RefCell<SimulationInner>>),
    ExternalActor {
        descriptor: u32,
        backend: Arc<dyn ActorBackend>,
    },
}

pub(crate) fn is_in_memory_simulation(value: &Value) -> bool {
    if let Value::Ref(reference) = value
        && let mo_heap::HeapObj::Capability(capability) = reference.obj()
    {
        matches!(
            capability.inner.downcast_ref::<SimHandle>(),
            Some(SimHandle::Simulation(_))
        )
    } else {
        false
    }
}

pub enum ActorCallReply {
    Ok {
        bytes: Vec<u8>,
        result_type: u32,
    },
    MutatingReply {
        is_err: bool,
        bytes: Vec<u8>,
    },
    Down,
    Failed,
    MemoryExceeded,
    CopyInFailed {
        arg_idx: usize,
        refusal: &'static str,
    },
    CopyOutFailed(&'static str),
    Other(String),
}

pub enum ActorReplySink {
    Channel(SyncSender<ActorCallReply>),
    Callback(Box<dyn FnOnce(ActorCallReply) + Send + 'static>),
}

impl ActorReplySink {
    pub fn send(self, reply: ActorCallReply) {
        match self {
            Self::Channel(tx) => {
                let _ = tx.send(reply);
            }
            Self::Callback(cb) => cb(reply),
        }
    }
}

pub trait ActorBackend: Send + Sync + 'static {
    fn call(&self, tool: u32, tool_name: &str, encoded_args: Vec<Vec<u8>>) -> ActorCallReply;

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
        on_reply(self.call(tool, tool_name, encoded_args));
    }

    fn is_running(&self) -> bool {
        true
    }
}

pub(crate) struct AsyncSimTarget {
    backend: Arc<dyn ActorBackend>,
}

impl AsyncSimTarget {
    pub(crate) fn call_async(
        self,
        tool: u32,
        tool_name: &str,
        encoded_args: Vec<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        on_reply: Box<dyn FnOnce(ActorCallReply) + Send + 'static>,
    ) {
        self.backend
            .call_async(tool, tool_name, encoded_args, cancel, on_reply);
    }
}

pub(crate) fn find_actor_service_for_param(
    file: &BytecodeFile,
    main_fn: u32,
    param_idx: u32,
) -> Option<u32> {
    let dbg = &file.debug[main_fn as usize];
    for rn in &dbg.names {
        if rn.reg != param_idx || rn.code_start != 0 {
            continue;
        }
        let nm = file.string(rn.name);
        let mod_name = nm.strip_prefix("%actor.")?;
        for (s, svc) in file.services.iter().enumerate() {
            if !crate::is_actor_service(file, s) {
                continue;
            }
            let mname = file.string(file.modules[svc.module as usize].name);
            if mname == mod_name {
                return Some(s as u32);
            }
        }
        return None;
    }
    None
}

pub(crate) struct SendProcessActor {
    ty: u32,
    descriptor: u32,
    backend: Arc<dyn ActorBackend>,
}

impl SendProcessActor {
    pub(crate) fn into_local(self) -> ProcessActor {
        ProcessActor {
            ty: self.ty,
            inner: Rc::new(SimHandle::ExternalActor {
                descriptor: self.descriptor,
                backend: self.backend,
            }),
        }
    }

    pub(crate) fn restore(&self, heap: &Heap) -> Result<Value, mo_heap::HeapError> {
        let handle = SimHandle::ExternalActor {
            descriptor: self.descriptor,
            backend: Arc::clone(&self.backend),
        };
        heap.alloc_capability(Capability::Simulation, self.ty, Rc::new(handle))
    }
}

pub(crate) struct ProcessActor {
    ty: u32,
    inner: Rc<dyn std::any::Any>,
}

pub(crate) fn process_actor(value: &Value) -> Option<ProcessActor> {
    let cap = value.as_capability();
    if cap.kind != Capability::Simulation || cap.inner.downcast_ref::<SimHandle>().is_none() {
        return None;
    }
    Some(ProcessActor {
        ty: cap.type_idx,
        inner: Rc::clone(&cap.inner),
    })
}

impl ProcessActor {
    pub(crate) fn try_into_send(self) -> Result<SendProcessActor, Self> {
        match self.inner.downcast_ref::<SimHandle>() {
            Some(SimHandle::ExternalActor {
                descriptor,
                backend,
            }) => Ok(SendProcessActor {
                ty: self.ty,
                descriptor: *descriptor,
                backend: Arc::clone(backend),
            }),
            _ => Err(self),
        }
    }

    pub(crate) fn restore(&self, heap: &Heap) -> Result<Value, mo_heap::HeapError> {
        heap.alloc_capability(Capability::Simulation, self.ty, Rc::clone(&self.inner))
    }
}

pub(crate) fn make_external_actor_capability(
    heap: &Heap,
    ty: u32,
    service_idx: u32,
    backend: Arc<dyn ActorBackend>,
) -> Result<Value, String> {
    let actor = SimHandle::ExternalActor {
        descriptor: service_idx,
        backend,
    };
    heap.alloc_capability(Capability::Simulation, ty, Rc::new(actor))
        .map_err(|_| "running out of memory".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActorRebindError {
    SchemaMismatch,
    Untransferable,
    OutOfMemory,
}

#[expect(
    clippy::too_many_arguments,
    reason = "actor rebinding compares old and current bytecode descriptors, name maps, and external backends"
)]
pub(crate) fn rebind_actor_for_swap(
    old_file: &BytecodeFile,
    cur_file: &BytecodeFile,
    old_actors_by_name: &HashMap<String, u32>,
    cur_actors_by_name: &HashMap<String, u32>,
    cur_external_actors: &HashMap<u32, Arc<dyn ActorBackend>>,
    same_generation: bool,
    dst_heap: &Heap,
    dst_ty: u32,
    old_val: &Value,
) -> Result<Value, ActorRebindError> {
    let cap = old_val.as_capability();
    if cap.kind != Capability::Simulation {
        return Err(ActorRebindError::SchemaMismatch);
    }
    let Some(sim_handle) = cap.inner.downcast_ref::<SimHandle>() else {
        return Err(ActorRebindError::Untransferable);
    };
    match sim_handle {
        SimHandle::ExternalActor {
            descriptor,
            backend,
        } => {
            if same_generation {
                return dst_heap
                    .alloc_capability(
                        Capability::Simulation,
                        dst_ty,
                        Rc::new(SimHandle::ExternalActor {
                            descriptor: *descriptor,
                            backend: Arc::clone(backend),
                        }),
                    )
                    .map_err(|_| ActorRebindError::OutOfMemory);
            }
            let actor_name = old_actors_by_name
                .iter()
                .find_map(|(name, &idx)| (idx == *descriptor).then_some(name.as_str()))
                .or_else(|| {
                    old_file
                        .services
                        .get(*descriptor as usize)
                        .and_then(|s| old_file.modules.get(s.module as usize))
                        .map(|m| old_file.string(m.name))
                })
                .ok_or(ActorRebindError::SchemaMismatch)?;
            let new_idx = cur_actors_by_name
                .get(actor_name)
                .copied()
                .or_else(|| {
                    cur_file.services.iter().enumerate().find_map(|(i, s)| {
                        cur_file
                            .modules
                            .get(s.module as usize)
                            .is_some_and(|m| cur_file.string(m.name) == actor_name)
                            .then_some(i as u32)
                    })
                })
                .ok_or(ActorRebindError::SchemaMismatch)?;
            let new_backend = cur_external_actors
                .get(&new_idx)
                .map(Arc::clone)
                .unwrap_or_else(|| Arc::clone(backend));
            dst_heap
                .alloc_capability(
                    Capability::Simulation,
                    dst_ty,
                    Rc::new(SimHandle::ExternalActor {
                        descriptor: new_idx,
                        backend: new_backend,
                    }),
                )
                .map_err(|_| ActorRebindError::OutOfMemory)
        }
        SimHandle::Simulation(_) => {
            if same_generation {
                dst_heap
                    .alloc_capability(Capability::Simulation, dst_ty, Rc::clone(&cap.inner))
                    .map_err(|_| ActorRebindError::OutOfMemory)
            } else {
                Err(ActorRebindError::Untransferable)
            }
        }
    }
}

pub(crate) fn decode_mutating_reply(
    caller_heap: &Heap,
    types: &mo_bytecode::types::TypeTable,
    handler_result_ty: u32,
    is_err: bool,
    bytes: &[u8],
    tool_name: &str,
) -> Result<Value, String> {
    let rdef = types.get(handler_result_ty);
    let is_result = rdef.kind == TypeKind::Choice
        && rdef
            .name
            .as_deref()
            .is_some_and(|n| n.starts_with("Result("));
    if is_result {
        if is_err {
            let err_ty = rdef
                .cases
                .get(1)
                .and_then(|c| c.fields.first())
                .map(|f| f.ty)
                .ok_or_else(|| {
                    format!("Actor reply copy-out: malformed error type; call {tool_name} executed")
                })?;
            let err_val = decode_value(caller_heap, types, err_ty, bytes).map_err(|e| {
                format!(
                    "Actor reply copy-out: {}; call {tool_name} executed",
                    e.refusal_message()
                )
            })?;
            caller_heap
                .make_case(types, handler_result_ty, 1, vec![err_val])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        } else {
            let pair_ty = rdef
                .cases
                .first()
                .and_then(|c| c.fields.first())
                .map(|f| f.ty)
                .ok_or_else(|| {
                    format!("Actor reply copy-out: malformed ok type; call {tool_name} executed")
                })?;
            let reply_ty = types
                .get(pair_ty)
                .parameters
                .get(1)
                .copied()
                .ok_or_else(|| {
                    format!("Actor reply copy-out: malformed pair type; call {tool_name} executed")
                })?;
            let reply_val = decode_value(caller_heap, types, reply_ty, bytes).map_err(|e| {
                format!(
                    "Actor reply copy-out: {}; call {tool_name} executed",
                    e.refusal_message()
                )
            })?;
            let layout = types.find_tuple_layout(pair_ty).ok_or_else(|| {
                format!("Actor reply copy-out: missing pair layout; call {tool_name} executed")
            })?;
            let pair = caller_heap
                .construct(types, layout, vec![Value::Unit, reply_val])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())?;
            caller_heap
                .make_case(types, handler_result_ty, 0, vec![pair])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        }
    } else {
        if is_err {
            return Err(format!(
                "Actor reply copy-out: unexpected error variant; call {tool_name} executed"
            ));
        }
        let reply_ty = rdef.parameters.get(1).copied().ok_or_else(|| {
            format!("Actor reply copy-out: malformed pair type; call {tool_name} executed")
        })?;
        let reply_val = decode_value(caller_heap, types, reply_ty, bytes).map_err(|e| {
            format!(
                "Actor reply copy-out: {}; call {tool_name} executed",
                e.refusal_message()
            )
        })?;
        let layout = types.find_tuple_layout(handler_result_ty).ok_or_else(|| {
            format!("Actor reply copy-out: missing pair layout; call {tool_name} executed")
        })?;
        caller_heap
            .construct(types, layout, vec![Value::Unit, reply_val])
            .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
    }
}

pub(crate) fn encode_remote_actor_args(
    file: &BytecodeFile,
    descriptor: u32,
    expected_descriptor: u32,
    tool: u32,
    args: &[Value],
) -> Result<(String, Vec<Vec<u8>>), String> {
    let service = &file.services[descriptor as usize];
    let handler = &service.tools[tool as usize];
    let tool_name = file.string(handler.name).to_string();
    if descriptor != expected_descriptor {
        return Err("Actor call selected mismatched actor descriptor".to_string());
    }

    let tool_args = &args[1..];
    let mut encoded_args = Vec::with_capacity(handler.argument_types.len());
    let mut message_bytes: u64 = LOG_RECORD_HEADER_BYTES as u64;
    for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
        let mut bytes = Vec::new();
        if let Err(e) = encode_value(&file.types, arg_ty, &tool_args[i], &mut bytes) {
            let aname = file.string(handler.argument_names[i]);
            return Err(format!(
                "Actor argument {aname} copy-in: {}; nothing was queued or committed",
                e.refusal_message()
            ));
        }
        message_bytes += 4 + bytes.len() as u64;
        encoded_args.push(bytes);
    }
    if !handler.read_only && message_bytes > MO_LIMIT_SAVED_BYTES {
        return Err(format!(
            "Actor admission: aggregate message is {message_bytes} bytes, exceeding MO_LIMIT_SAVED_BYTES ({MO_LIMIT_SAVED_BYTES})"
        ));
    }
    Ok((tool_name, encoded_args))
}

pub(crate) fn decode_remote_actor_reply(
    file: &BytecodeFile,
    caller_heap: &Heap,
    descriptor: u32,
    tool: u32,
    result_type: u32,
    reply: ActorCallReply,
) -> Result<Value, String> {
    let service = &file.services[descriptor as usize];
    let handler = &service.tools[tool as usize];
    let tool_name = file.string(handler.name);
    match reply {
        ActorCallReply::Ok {
            bytes,
            result_type: _remote_result_type,
        } => {
            let copied_reply = decode_value(caller_heap, &file.types, handler.result_type, &bytes)
                .map_err(|e| {
                    format!(
                        "Actor reply copy-out: {}; call {tool_name} executed",
                        e.refusal_message()
                    )
                })?;
            caller_heap
                .make_case(&file.types, result_type, 0, vec![copied_reply])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        }
        ActorCallReply::MutatingReply { is_err, bytes } => {
            let copied_reply = decode_mutating_reply(
                caller_heap,
                &file.types,
                handler.result_type,
                is_err,
                &bytes,
                tool_name,
            )?;
            caller_heap
                .make_case(&file.types, result_type, 0, vec![copied_reply])
                .map_err(|_| "Actor reply copy-out: allocation failed".to_string())
        }
        ActorCallReply::Down => make_sim_send_error(
            caller_heap,
            file,
            result_type,
            true,
            "Actor call: allocation failed while returning error".to_string(),
        ),
        ActorCallReply::Failed => make_sim_send_error(
            caller_heap,
            file,
            result_type,
            false,
            "Actor call: allocation failed while returning error".to_string(),
        ),
        ActorCallReply::MemoryExceeded => {
            Err("Actor admission refused; mailbox or memory full".to_string())
        }
        ActorCallReply::CopyInFailed { arg_idx, refusal } => {
            let aname = file.string(handler.argument_names[arg_idx]);
            Err(format!(
                "Actor argument {aname} copy-in: {refusal}; nothing was queued or committed"
            ))
        }
        ActorCallReply::CopyOutFailed(refusal) => Err(format!(
            "Actor reply copy-out: {refusal}; call {tool_name} executed"
        )),
        ActorCallReply::Other(msg) => Err(msg),
    }
}

pub(crate) struct PreparedAsyncSimSend {
    pub(crate) target: AsyncSimTarget,
    pub(crate) tool_name: String,
    pub(crate) encoded_args: Vec<Vec<u8>>,
}

pub(crate) fn prepare_async_sim_send(
    file: &BytecodeFile,
    sim_op: SimOpId,
    descriptor: u32,
    tool: u32,
    args: &[Value],
) -> Result<Option<PreparedAsyncSimSend>, String> {
    if sim_op != SimOpId::Send || args.is_empty() {
        return Ok(None);
    }
    let Some(handle) = args[0].as_capability().inner.downcast_ref::<SimHandle>() else {
        return Ok(None);
    };
    match handle {
        SimHandle::ExternalActor {
            descriptor: actor_descriptor,
            backend,
        } => {
            let (tool_name, encoded_args) =
                encode_remote_actor_args(file, descriptor, *actor_descriptor, tool, args)?;
            Ok(Some(PreparedAsyncSimSend {
                target: AsyncSimTarget {
                    backend: Arc::clone(backend),
                },
                tool_name,
                encoded_args,
            }))
        }
        SimHandle::Simulation(_) => Ok(None),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared remote actor call marshaling helper"
)]
pub(crate) fn call_remote_actor(
    file: &BytecodeFile,
    caller_heap: &Heap,
    sim_op: SimOpId,
    descriptor: u32,
    expected_descriptor: u32,
    tool: u32,
    result_type: u32,
    args: &[Value],
    dispatch: impl FnOnce(&str, Vec<Vec<u8>>) -> ActorCallReply,
) -> Result<Value, String> {
    debug_assert_eq!(sim_op, SimOpId::Send);
    let (tool_name, encoded_args) =
        encode_remote_actor_args(file, descriptor, expected_descriptor, tool, args)?;
    let reply = dispatch(&tool_name, encoded_args);
    decode_remote_actor_reply(file, caller_heap, descriptor, tool, result_type, reply)
}

pub(crate) fn make_sim_send_error(
    heap: &Heap,
    file: &BytecodeFile,
    result_type: u32,
    is_down: bool,
    alloc_msg: String,
) -> Result<Value, String> {
    let err_ty = file.types.get(result_type).cases[1].fields[0].ty;
    let err_tag = if is_down { 0 } else { 1 };
    let err_val = heap
        .make_case(&file.types, err_ty, err_tag, Vec::new())
        .map_err(|_| alloc_msg.clone())?;
    heap.make_case(&file.types, result_type, 1, vec![err_val])
        .map_err(|_| alloc_msg)
}
