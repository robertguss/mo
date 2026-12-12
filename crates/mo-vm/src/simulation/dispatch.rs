use super::*;

pub(super) fn decode_mutating_reply(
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

#[expect(
    clippy::too_many_arguments,
    reason = "shared remote actor call marshaling helper"
)]
pub(super) fn call_remote_actor(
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
    let service = &file.services[descriptor as usize];
    let handler = &service.tools[tool as usize];
    let tool_name = file.string(handler.name);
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

    match dispatch(tool_name, encoded_args) {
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

fn make_sim_send_error(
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

pub(crate) fn exec_sim(
    prog: &ProgramView<'_>,
    caller_heap: &Heap,
    sim_op: SimOpId,
    descriptor: u32,
    tool: u32,
    result_type: u32,
    args: &[Value],
) -> Result<Value, String> {
    let file = prog.file;
    if sim_op == SimOpId::Start {
        let start_time = args[0].as_time();
        let Ok(store) = SimStore::open() else {
            return Err("Simulation.start: MO_LIMIT_STORES (8) or store memory limit".to_string());
        };
        let mut inner = SimulationInner {
            descriptor,
            store,
            loop_state: None,
            time: ServiceTime {
                now: start_time,
                elapsed: 0,
            },
        };
        inner.open_and_drain(prog, SimOpId::Start)?;
        let handle = SimHandle::Simulation(RefCell::new(inner));
        return caller_heap
            .alloc_capability(Capability::Simulation, result_type, Rc::new(handle))
            .map_err(|_| "Simulation.start: handle allocation failed".to_string());
    }

    #[expect(
        clippy::expect_used,
        reason = "verified bytecode guarantees Simulation capability operand"
    )]
    let handle = args[0]
        .as_capability()
        .inner
        .downcast_ref::<SimHandle>()
        .expect("Simulation capability");

    match handle {
        SimHandle::LiveActor(cell) => {
            debug_assert_eq!(sim_op, SimOpId::Send);
            let mut actor = cell.borrow_mut();
            let service = &file.services[descriptor as usize];
            let handler = &service.tools[tool as usize];
            let tool_name = file.string(handler.name);
            if descriptor != actor.descriptor {
                return Err("Actor call selected mismatched actor descriptor".to_string());
            }

            if !actor.is_running() {
                return make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    true,
                    "Actor call: allocation failed while returning error".to_string(),
                );
            }

            actor.drain_pending(prog);
            if !actor.is_running() {
                return make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    true,
                    "Actor call: allocation failed while returning error".to_string(),
                );
            }

            let tool_args = &args[1..];
            let mut copied = Vec::with_capacity(handler.argument_types.len());
            let mut message_bytes: u64 = LOG_RECORD_HEADER_BYTES as u64;
            {
                let Some(lp) = actor.loop_state.as_ref() else {
                    return make_sim_send_error(
                        caller_heap,
                        file,
                        result_type,
                        true,
                        "Actor call: allocation failed while returning error".to_string(),
                    );
                };
                for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
                    match copy_saved(&file.types, &lp.heap, arg_ty, &tool_args[i]) {
                        Ok((v, enc_len)) => {
                            copied.push(v);
                            message_bytes += 4 + enc_len as u64;
                        }
                        Err(e) => {
                            let aname = file.string(handler.argument_names[i]);
                            return Err(format!(
                                "Actor argument {aname} copy-in: {}; nothing was queued or committed",
                                e.refusal_message()
                            ));
                        }
                    }
                }
            }
            if !handler.read_only && message_bytes > MO_LIMIT_SAVED_BYTES {
                return Err(format!(
                    "Actor admission: aggregate message is {message_bytes} bytes, exceeding MO_LIMIT_SAVED_BYTES ({MO_LIMIT_SAVED_BYTES})"
                ));
            }
            let outcome = execute_actor_tool(prog, &mut actor, tool, &copied);
            drop(copied);
            match outcome {
                RawActorReply::Ok {
                    value: raw,
                    result_type: reply_ty,
                } => {
                    let (copied_reply, _) = copy_saved(&file.types, caller_heap, reply_ty, &raw)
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
                RawActorReply::Down => make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    true,
                    "Actor call: allocation failed while returning error".to_string(),
                ),
                RawActorReply::Failed => make_sim_send_error(
                    caller_heap,
                    file,
                    result_type,
                    false,
                    "Actor call: allocation failed while returning error".to_string(),
                ),
                RawActorReply::MemoryExceeded => {
                    Err("Actor admission refused; mailbox or memory full".to_string())
                }
                RawActorReply::Other(msg) => Err(msg),
            }
        }

        SimHandle::SharedActor {
            descriptor: actor_descriptor,
            runtime,
        } => call_remote_actor(
            file,
            caller_heap,
            sim_op,
            descriptor,
            *actor_descriptor,
            tool,
            result_type,
            args,
            |_, encoded_args| runtime.call(descriptor, tool, encoded_args),
        ),

        SimHandle::ExternalActor {
            descriptor: actor_descriptor,
            backend,
        } => call_remote_actor(
            file,
            caller_heap,
            sim_op,
            descriptor,
            *actor_descriptor,
            tool,
            result_type,
            args,
            |tool_name, encoded_args| backend.call(tool, tool_name, encoded_args),
        ),

        SimHandle::Simulation(cell) => {
            let mut sim = cell.borrow_mut();
            match sim_op {
                SimOpId::Start => unreachable!(),
                SimOpId::Send => {
                    let service = &file.services[descriptor as usize];
                    let handler = &service.tools[tool as usize];
                    let tool_name = file.string(handler.name);
                    if descriptor != sim.descriptor {
                        let sel_mod = file.string(file.modules[service.module as usize].name);
                        let act_mod = file.string(
                            file.modules[file.services[sim.descriptor as usize].module as usize]
                                .name,
                        );
                        return Err(format!(
                            "Simulation.send selected {sel_mod}.{tool_name}, but this simulation runs {act_mod}; nothing was queued or committed"
                        ));
                    }
                    if !sim.is_running() {
                        return make_sim_send_error(
                            caller_heap,
                            file,
                            result_type,
                            true,
                            "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                        );
                    }
                    sim.drain_all(prog, SimOpId::Send, None)?;

                    let tool_args = &args[1..];
                    let mut copied = Vec::with_capacity(handler.argument_types.len());
                    let mut message_bytes: u64 = LOG_RECORD_HEADER_BYTES as u64;
                    {
                        let Some(lp) = sim.loop_state.as_ref() else {
                            return make_sim_send_error(
                                caller_heap,
                                file,
                                result_type,
                                true,
                                "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                            );
                        };
                        for (i, &arg_ty) in handler.argument_types.iter().enumerate() {
                            match copy_saved(&file.types, &lp.heap, arg_ty, &tool_args[i]) {
                                Ok((v, enc_len)) => {
                                    copied.push(v);
                                    message_bytes += 4 + enc_len as u64;
                                }
                                Err(e) => {
                                    let aname = file.string(handler.argument_names[i]);
                                    return Err(format!(
                                        "Simulation argument {aname} copy-in: {}; nothing was queued or committed",
                                        e.refusal_message()
                                    ));
                                }
                            }
                        }
                    }
                    if !handler.read_only && message_bytes > MO_LIMIT_SAVED_BYTES {
                        return Err(format!(
                            "Simulation admission: aggregate saved message is {message_bytes} bytes, exceeding MO_LIMIT_SAVED_BYTES ({MO_LIMIT_SAVED_BYTES}); nothing was queued or committed; no handler ran"
                        ));
                    }
                    let sim_time = sim.time;
                    let Some(lp) = sim.loop_state.as_mut() else {
                        return make_sim_send_error(
                            caller_heap,
                            file,
                            result_type,
                            true,
                            "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                        );
                    };
                    let enq_status = lp.enqueue(file, true, tool, &copied, sim_time);
                    drop(copied);
                    if enq_status == ServiceStatus::Memory {
                        return Err(
                            "Simulation admission refused; nothing was queued or committed; no handler ran".to_string(),
                        );
                    }
                    if enq_status != ServiceStatus::Ok {
                        return match enq_status {
                            ServiceStatus::Down => make_sim_send_error(
                                caller_heap,
                                file,
                                result_type,
                                true,
                                "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                            ),
                            other => Err(format!("Simulation.send: {}", other.text())),
                        };
                    }

                    let Some((reply, copied_reply)) =
                        sim.drain_all(prog, SimOpId::Send, Some(caller_heap))?
                    else {
                        return Err("Simulation.send: tool call produced no reply".to_string());
                    };
                    match reply.status {
                        ServiceStatus::Ok => {
                            let Some(val) = copied_reply else {
                                return Err("Simulation.send: ok reply missing value".to_string());
                            };
                            let upd = if reply.updated {
                                "; its update was committed"
                            } else {
                                ""
                            };
                            caller_heap
                                .make_case(&file.types, result_type, 0, vec![val])
                                .map_err(|_| {
                                    format!(
                                        "Simulation reply copy-out: allocation; tool {tool_name} executed{upd}; no rollback or retry"
                                    )
                                })
                        }
                        ServiceStatus::Down => make_sim_send_error(
                            caller_heap,
                            file,
                            result_type,
                            true,
                            "Simulation.send: allocation failed while returning ServiceDown; nothing was queued or committed".to_string(),
                        ),
                        ServiceStatus::Defect | ServiceStatus::Work | ServiceStatus::Memory => {
                            make_sim_send_error(
                                caller_heap,
                                file,
                                result_type,
                                false,
                                format!(
                                    "Simulation.send: allocation failed while returning ToolFailed; tool {tool_name} failed and nothing was committed"
                                ),
                            )
                        }
                        other => Err(format!("Simulation.send: {}", other.text())),
                    }
                }
                SimOpId::Advance => {
                    let by = args[1].as_duration();
                    if by < 0
                        || i128::from(sim.time.now) + i128::from(by) > i128::from(MO_TIME_MAX_US)
                    {
                        return Err(
                            "Simulation.advance needs a nonnegative duration ending no later than year 9999".to_string(),
                        );
                    }
                    let until = sim.time.elapsed.saturating_add(by as u64);
                    let target = sim.time.now + by;
                    if sim.is_running() {
                        sim.drain_all(prog, SimOpId::Advance, None)?;
                        let (firings, _) = sim
                            .loop_state
                            .as_ref()
                            .map_or((0, 0), |lp| lp.deadlines(until));
                        if firings > MO_LIMIT_SIMULATION_TICKS {
                            return Err(format!(
                                "Simulation.advance: {firings} firings exceed MO_LIMIT_SIMULATION_TICKS ({MO_LIMIT_SIMULATION_TICKS}); no handler ran, the clock did not move and nothing was committed"
                            ));
                        }
                        loop {
                            let (count, next) = sim
                                .loop_state
                                .as_ref()
                                .map_or((0, 0), |lp| lp.deadlines(until));
                            if count == 0 {
                                break;
                            }
                            debug_assert!(next >= sim.time.elapsed);
                            sim.time.now += (next - sim.time.elapsed) as i64;
                            sim.time.elapsed = next;
                            sim.drain_all(prog, SimOpId::Advance, None)?;
                        }
                    }
                    sim.time = ServiceTime {
                        now: target,
                        elapsed: until,
                    };
                    Ok(Value::Unit)
                }
                SimOpId::Crash => {
                    sim.loop_state = None;
                    Ok(Value::Unit)
                }
                SimOpId::Restart => {
                    if sim.is_running() {
                        return Err("Actor.restart needs a crashed or stopped service".to_string());
                    }
                    sim.open_and_drain(prog, SimOpId::Restart)?;
                    Ok(Value::Unit)
                }
            }
        }
    }
}
