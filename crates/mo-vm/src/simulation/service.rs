use super::*;

fn encoded_copy(
    heap: &Heap,
    file: &BytecodeFile,
    ty: u32,
    val: &Value,
    encoded: &mut Vec<u8>,
) -> Result<Value, SavedError> {
    encoded.clear();
    let unshared = encode_value_unshared(&file.types, ty, val, encoded)?;
    if unshared {
        Ok(val.clone())
    } else {
        decode_value(heap, &file.types, ty, encoded)
    }
}

fn extract_replacement(
    heap: &Heap,
    file: &BytecodeFile,
    service: &ServiceDef,
    timer: bool,
    handler: u32,
    result_type: u32,
    value: &Value,
) -> Option<Value> {
    if !timer && service.tools[handler as usize].read_only {
        return None;
    }
    if timer {
        return Some(value.clone());
    }
    let payload = if file.types.get(result_type).kind == TypeKind::Choice {
        if value.as_tag() != 0 {
            return None;
        }
        heap.extract_case_field(&file.types, result_type, value, 0, 0)
    } else {
        value.clone()
    };
    Some(heap.extract_field(&payload, 0))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal service handler helper forwards VM, service, and buffer state"
)]
fn call_handler(
    prog: &ProgramView<'_>,
    heap: &Heap,
    service: &ServiceDef,
    timer: bool,
    handler: u32,
    state: &Value,
    arrival: i64,
    arguments: &[Value],
    persist_buf: Option<&mut Vec<u8>>,
) -> ServiceCallResult {
    let function = if timer {
        service.timers[handler as usize].function
    } else {
        service.tools[handler as usize].function
    };
    let fn_def = &prog.file.functions[function as usize];
    let mut call_args = Vec::with_capacity(fn_def.parameters.len());
    call_args.push(state.clone());
    call_args.push(Value::Time(arrival));
    for arg in arguments {
        call_args.push(arg.clone());
    }
    let (status, value, defect) = invoke_service_fn(prog, heap, function, call_args);
    let returned = status == ServiceStatus::Ok;
    let mut result = ServiceCallResult {
        function,
        result_type: fn_def.result_type,
        status,
        returned,
        updated: false,
        value,
        new_state: None,
        defect,
    };
    if !returned {
        return result;
    }
    let Some(val_ref) = result.value.as_ref() else {
        return result;
    };
    let Some(next) = extract_replacement(
        heap,
        prog.file,
        service,
        timer,
        handler,
        fn_def.result_type,
        val_ref,
    ) else {
        return result;
    };
    if let Some(encoded) = persist_buf {
        match encoded_copy(heap, prog.file, service.state_type, &next, encoded) {
            Ok(copied) => {
                result.new_state = Some(copied);
                result.updated = true;
            }
            Err(_) => {
                result.status = ServiceStatus::Memory;
            }
        }
    } else {
        result.new_state = Some(next);
        result.updated = true;
    }
    result
}

fn record_window(times: &mut Vec<u64>, now: u64, window: u64) -> usize {
    times.retain(|&t| now.saturating_sub(t) < window);
    times.push(now);
    times.len()
}

fn advance_timer_state(timer: &mut ServiceTimerState, elapsed: u64) {
    let diff = u128::from(elapsed) - u128::from(timer.next);
    let interval = u128::from(timer.interval);
    let steps = diff / interval + 1;
    let next = u128::from(timer.next) + steps * interval;
    timer.next = u64::try_from(next).unwrap_or(u64::MAX);
}

impl ServiceLoop {
    pub(super) fn open(
        prog: &ProgramView<'_>,
        descriptor: u32,
        store: Option<&mut SimStore>,
        time: ServiceTime,
    ) -> Result<Self, FailureInfo> {
        let service = &prog.file.services[descriptor as usize];
        let limits = service_limits();
        let heap = Heap::new(limits.heap_size);
        let ikey = image_key(prog.file, descriptor);

        let mut timers = Vec::with_capacity(service.timers.len());
        for t in &service.timers {
            let (status, val, defect) = invoke_service_fn(prog, &heap, t.interval, Vec::new());
            if status != ServiceStatus::Ok {
                return Err(FailureInfo {
                    status,
                    now: time.now,
                    function: t.interval,
                    defect: defect.map(Box::new),
                });
            }
            let Some(val) = val else {
                return Err(FailureInfo {
                    status: ServiceStatus::Defect,
                    now: time.now,
                    function: t.interval,
                    defect: None,
                });
            };
            let interval = val.as_duration();
            if interval <= 0 {
                return Err(FailureInfo {
                    status: ServiceStatus::Interval,
                    now: time.now,
                    function: t.interval,
                    defect: None,
                });
            }
            timers.push(ServiceTimerState {
                interval: interval as u64,
                next: time.elapsed,
                waiting: false,
            });
        }

        let mut sequence = 0u64;
        let mut snapshot_sequence = 0u64;
        let mut current_encoding = Vec::new();
        let mut found = false;
        let mut snapshot_due = false;
        let mut state_opt: Option<Value> = None;

        if let Some(ref st) = store {
            let records = st.load_records();
            for rec in records {
                if rec.image != ikey {
                    return Err(FailureInfo {
                        status: ServiceStatus::SavedInvalid,
                        now: time.now,
                        function: NO_INDEX,
                        defect: None,
                    });
                }
                if rec.kind == StoreRecordKind::State {
                    if found {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let Ok(decoded) =
                        decode_value(&heap, &prog.file.types, service.state_type, &rec.bytes)
                    else {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    };
                    current_encoding = rec.bytes;
                    state_opt = Some(decoded);
                    found = true;
                    sequence = rec.sequence;
                    snapshot_sequence = rec.sequence;
                } else {
                    if !found || rec.sequence != sequence + 1 {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let Some((hdr, mut pos)) = read_log_record_header(&rec.bytes) else {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    };
                    if !(MO_TIME_MIN_US..=MO_TIME_MAX_US).contains(&hdr.arrival)
                        || (hdr.handler as usize)
                            >= if hdr.timer {
                                service.timers.len()
                            } else {
                                service.tools.len()
                            }
                    {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let expected_arg_types = if hdr.timer {
                        &[][..]
                    } else {
                        let tool = &service.tools[hdr.handler as usize];
                        if tool.read_only {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        }
                        &tool.argument_types[..]
                    };
                    if hdr.count as usize != expected_arg_types.len() {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let mut decoded_args = Vec::with_capacity(expected_arg_types.len());
                    for &arg_ty in expected_arg_types {
                        if pos + LOG_RECORD_LENGTH_BYTES > rec.bytes.len() {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        }
                        let alen = u32::from_le_bytes([
                            rec.bytes[pos],
                            rec.bytes[pos + 1],
                            rec.bytes[pos + 2],
                            rec.bytes[pos + 3],
                        ]) as usize;
                        pos += LOG_RECORD_LENGTH_BYTES;
                        if pos + alen > rec.bytes.len() {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        }
                        let Ok(v) = decode_value(
                            &heap,
                            &prog.file.types,
                            arg_ty,
                            &rec.bytes[pos..pos + alen],
                        ) else {
                            return Err(FailureInfo {
                                status: ServiceStatus::SavedInvalid,
                                now: time.now,
                                function: NO_INDEX,
                                defect: None,
                            });
                        };
                        decoded_args.push(v);
                        pos += alen;
                    }
                    if pos != rec.bytes.len() {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    }
                    let mut encoded = Vec::new();
                    let Some(cur_state) = state_opt.as_ref() else {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    };
                    let call = call_handler(
                        prog,
                        &heap,
                        service,
                        hdr.timer,
                        hdr.handler,
                        cur_state,
                        hdr.arrival,
                        &decoded_args,
                        Some(&mut encoded),
                    );
                    if !call.updated {
                        let status = if !call.returned
                            && matches!(call.status, ServiceStatus::Memory | ServiceStatus::Work)
                        {
                            call.status
                        } else {
                            ServiceStatus::SavedInvalid
                        };
                        return Err(FailureInfo {
                            status,
                            now: time.now,
                            function: call.function,
                            defect: call.defect.map(Box::new),
                        });
                    }
                    if fnv1a(FNV_OFFSET, &encoded) != hdr.state_checksum {
                        return Err(FailureInfo {
                            status: ServiceStatus::SavedInvalid,
                            now: time.now,
                            function: call.function,
                            defect: None,
                        });
                    }
                    current_encoding = encoded;
                    state_opt = call.new_state;
                    sequence = rec.sequence;
                }
            }
            if found
                && sequence != snapshot_sequence
                && sequence.is_multiple_of(MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES)
            {
                snapshot_due = true;
            }
        }

        let mut initial_encoded = Vec::new();
        let state = if let Some(s) = state_opt {
            s
        } else {
            let (status, val, defect) = invoke_service_fn(prog, &heap, service.start, Vec::new());
            if status != ServiceStatus::Ok {
                return Err(FailureInfo {
                    status,
                    now: time.now,
                    function: service.start,
                    defect: defect.map(Box::new),
                });
            }
            let Some(raw_state) = val else {
                return Err(FailureInfo {
                    status: ServiceStatus::Defect,
                    now: time.now,
                    function: service.start,
                    defect: None,
                });
            };
            if store.is_some() {
                match encoded_copy(
                    &heap,
                    prog.file,
                    service.state_type,
                    &raw_state,
                    &mut initial_encoded,
                ) {
                    Ok(copied) => {
                        snapshot_due = true;
                        copied
                    }
                    Err(_) => {
                        return Err(FailureInfo {
                            status: ServiceStatus::Memory,
                            now: time.now,
                            function: service.start,
                            defect: None,
                        });
                    }
                }
            } else {
                raw_state
            }
        };

        if let Some(st) = store
            && snapshot_due
        {
            let bytes = if !initial_encoded.is_empty() {
                initial_encoded.clone()
            } else {
                current_encoding.clone()
            };
            if !st.save_snapshot(sequence, ikey, bytes) {
                return Err(FailureInfo {
                    status: ServiceStatus::Store,
                    now: time.now,
                    function: NO_INDEX,
                    defect: None,
                });
            }
            snapshot_sequence = sequence;
        }
        if !initial_encoded.is_empty() {
            current_encoding = initial_encoded;
        }

        let mut svc = Self {
            descriptor,
            image_key: ikey,
            heap,
            state,
            timers,
            mailbox: VecDeque::new(),
            running: true,
            sequence,
            snapshot_sequence,
            current_encoding,
            failures: Vec::new(),
            restarts: Vec::new(),
            last_clock: time.elapsed,
        };
        svc.start_timers(time);
        Ok(svc)
    }

    fn poll_timers(&mut self, time: ServiceTime) {
        self.last_clock = time.elapsed;
        for t in &mut self.timers {
            if t.waiting && t.next <= time.elapsed {
                advance_timer_state(t, time.elapsed);
            }
        }
        while (self.mailbox.len() as u64) < MO_LIMIT_SERVICE_MAILBOX {
            let mut first: Option<usize> = None;
            for (i, t) in self.timers.iter().enumerate() {
                if !t.waiting
                    && t.next <= time.elapsed
                    && first.is_none_or(|f| t.next < self.timers[f].next)
                {
                    first = Some(i);
                }
            }
            let Some(idx) = first else { break };
            self.mailbox.push_back(ServiceMessage {
                arrival: time.now,
                handler: idx as u32,
                timer: true,
                arguments: Vec::new(),
            });
            self.timers[idx].waiting = true;
            advance_timer_state(&mut self.timers[idx], time.elapsed);
        }
    }

    fn start_timers(&mut self, time: ServiceTime) {
        for t in &mut self.timers {
            t.waiting = false;
            t.next = time.elapsed;
        }
        self.poll_timers(time);
    }

    pub(super) fn deadlines(&self, until: u64) -> (u64, u64) {
        debug_assert!(self.mailbox.is_empty());
        if !self.running {
            return (0, 0);
        }
        let mut count: u128 = 0;
        let mut first: u128 = u128::from(u64::MAX) + 1;
        for t in &self.timers {
            if t.next > until {
                continue;
            }
            count += (u128::from(until) - u128::from(t.next)) / u128::from(t.interval) + 1;
            if u128::from(t.next) < first {
                first = u128::from(t.next);
            }
        }
        let next = if count != 0 { first as u64 } else { 0 };
        let clamped = u64::try_from(count).unwrap_or(u64::MAX);
        (clamped, next)
    }

    pub(super) fn enqueue(
        &mut self,
        file: &BytecodeFile,
        has_store: bool,
        tool: u32,
        arguments: &[Value],
        time: ServiceTime,
    ) -> ServiceStatus {
        if !self.running {
            return ServiceStatus::Down;
        }
        if (self.mailbox.len() as u64) >= MO_LIMIT_SERVICE_MAILBOX {
            return ServiceStatus::Busy;
        }
        let handler = &file.services[self.descriptor as usize].tools[tool as usize];
        let mut stored_args = Vec::with_capacity(arguments.len());
        let mut payload = LOG_RECORD_HEADER_BYTES;
        let mut encoded = Vec::new();
        for (i, arg) in arguments.iter().enumerate() {
            let arg_ty = handler.argument_types[i];
            if handler.read_only || !has_store {
                stored_args.push(arg.clone());
            } else {
                match encoded_copy(&self.heap, file, arg_ty, arg, &mut encoded) {
                    Ok(v) => {
                        payload = payload.saturating_add(LOG_RECORD_LENGTH_BYTES + encoded.len());
                        if (payload as u64) > MO_LIMIT_SAVED_BYTES {
                            return ServiceStatus::Memory;
                        }
                        stored_args.push(v);
                    }
                    Err(_) => return ServiceStatus::Memory,
                }
            }
        }
        self.mailbox.push_back(ServiceMessage {
            arrival: time.now,
            handler: tool,
            timer: false,
            arguments: stored_args,
        });
        ServiceStatus::Ok
    }

    fn persist(
        &mut self,
        file: &BytecodeFile,
        store: &mut SimStore,
        msg: &ServiceMessage,
        encoded_state: &[u8],
    ) -> bool {
        let mut bytes = Vec::new();
        let count = if msg.timer {
            0
        } else {
            file.services[self.descriptor as usize].tools[msg.handler as usize]
                .argument_types
                .len() as u32
        };
        let header = LogRecordHeader {
            timer: msg.timer,
            handler: msg.handler,
            arrival: msg.arrival,
            count,
            state_checksum: fnv1a(FNV_OFFSET, encoded_state),
        };
        write_log_record_header(&mut bytes, &header);
        let mut arg_buf = Vec::new();
        for i in 0..count as usize {
            arg_buf.clear();
            let arg_ty = file.services[self.descriptor as usize].tools[msg.handler as usize]
                .argument_types[i];
            if encode_value(&file.types, arg_ty, &msg.arguments[i], &mut arg_buf).is_err() {
                return false;
            }
            bytes.extend_from_slice(&(arg_buf.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&arg_buf);
        }
        if !store.append_log(self.sequence + 1, self.image_key, bytes) {
            return false;
        }
        self.sequence += 1;
        if self
            .sequence
            .is_multiple_of(MO_LIMIT_SERVICE_SNAPSHOT_MESSAGES)
        {
            if !store.save_snapshot(self.sequence, self.image_key, encoded_state.to_vec()) {
                return false;
            }
            self.snapshot_sequence = self.sequence;
        }
        true
    }

    fn drain_mailbox(&mut self, keep_tools: bool) {
        let old = std::mem::take(&mut self.mailbox);
        for msg in old {
            if keep_tools && !msg.timer {
                self.mailbox.push_back(msg);
            }
        }
    }

    fn supervise(&mut self, time: ServiceTime) -> bool {
        let fail_count = record_window(
            &mut self.failures,
            time.elapsed,
            MO_LIMIT_SERVICE_FAILURE_WINDOW_US,
        );
        if (fail_count as u64) != MO_LIMIT_SERVICE_FAILURES {
            return false;
        }
        self.failures.clear();
        let restart_count = record_window(
            &mut self.restarts,
            time.elapsed,
            MO_LIMIT_SERVICE_RESTART_WINDOW_US,
        );
        self.running = (restart_count as u64) != MO_LIMIT_SERVICE_RESTARTS;
        self.drain_mailbox(self.running);
        if self.running {
            self.start_timers(time);
        }
        true
    }

    pub(super) fn step(
        &mut self,
        prog: &ProgramView<'_>,
        store: Option<&mut SimStore>,
        time: ServiceTime,
    ) -> Option<(StepReply, Option<FailureInfo>, bool)> {
        if !self.running {
            return None;
        }
        self.poll_timers(time);
        let msg = self.mailbox.pop_front()?;
        if msg.timer {
            self.timers[msg.handler as usize].waiting = false;
        }
        let service = &prog.file.services[self.descriptor as usize];
        let mut encoded = Vec::new();
        let call = call_handler(
            prog,
            &self.heap,
            service,
            msg.timer,
            msg.handler,
            &self.state,
            msg.arrival,
            &msg.arguments,
            if store.is_some() {
                Some(&mut encoded)
            } else {
                None
            },
        );

        let mut status = call.status;
        let mut updated = call.updated;
        let mut event_failure: Option<FailureInfo> = None;

        if call.returned {
            if status != ServiceStatus::Ok {
            } else if updated {
                if let Some(st) = store {
                    if !self.persist(prog.file, st, &msg, &encoded) {
                        status = ServiceStatus::Store;
                        updated = false;
                        self.running = false;
                        event_failure = Some(FailureInfo {
                            status: ServiceStatus::Store,
                            now: time.now,
                            function: NO_INDEX,
                            defect: None,
                        });
                    } else {
                        self.current_encoding = encoded;
                    }
                }
                if updated && let Some(next_state) = call.new_state {
                    self.state = next_state;
                }
            }
        }

        let reply_value = if call.returned && status == ServiceStatus::Ok {
            call.value
        } else {
            None
        };
        let reply = StepReply {
            timer: msg.timer,
            handler: msg.handler,
            updated,
            status,
            result_type: call.result_type,
            value: reply_value,
            defect: call.defect,
        };

        let mut restarted = false;
        if !call.returned || status == ServiceStatus::Memory {
            restarted = self.supervise(time);
        }
        if !self.running {
            self.drain_mailbox(false);
        } else {
            self.poll_timers(time);
        }
        Some((reply, event_failure, restarted))
    }
}
