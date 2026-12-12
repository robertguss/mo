use super::*;

impl ProtocolServer {
    pub(super) fn dispatch_operator_view(
        &mut self,
        idx: usize,
        proc: &mut Process<'_>,
        id_val: Value,
        view_id: i64,
        args_json: Value,
        offset: i64,
    ) {
        let mut refused = false;
        let json_opt = if view_id == 7 {
            self.build_export_view(proc, args_json, offset, &mut refused)
        } else if view_id == 8 {
            self.build_failures_view(proc, args_json)
        } else {
            self.build_observation_view(proc, view_id, args_json, offset)
        };
        let Some(json_val) = json_opt else {
            self.send_fallback(idx, "memory_limit", "none");
            return;
        };

        let pfile = self.protocol.file();
        let op_fn = &pfile.functions[self.fns.get(Pf::OperatorReply) as usize];
        let (rep_out, _) = proc.call_with_budget(
            self.fns.get(Pf::OperatorReply),
            vec![
                id_val,
                json_val,
                Value::Bool(refused),
                Value::Int(MO_LIMIT_MCP_RESPONSE_BYTES as i64),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let scratch_peak = proc.heap().budget().scratch_peak();
        if scratch_peak > self.view_scratch_peak {
            self.view_scratch_peak = scratch_peak;
        }
        let body_text = match rep_out {
            Outcome::Returned(v) if v.as_tag() == 1 => {
                let Some(b) = choice_field(pfile, op_fn.result_type, &v, 0) else {
                    self.send_fallback(idx, "response_limit", "none");
                    return;
                };
                b.as_text().to_string()
            }
            _ => {
                self.send_fallback(idx, "response_limit", "none");
                return;
            }
        };
        self.respond_http_text(idx, proc, 200, &body_text);
    }

    fn build_observation_view(
        &mut self,
        proc: &mut Process<'_>,
        view_id: i64,
        args_json: Value,
        offset: i64,
    ) -> Option<Value> {
        let pfile = self.protocol.file();
        let ptypes = &pfile.types;
        let view_fn = &pfile.functions[self.fns.get(Pf::View) as usize];
        let obs_ty = view_fn.parameters[2].ty;
        let stats_ty = ptypes.get(obs_ty).cases[0].fields[4].ty;
        let msg_list_ty = ptypes.get(obs_ty).cases[0].fields[5].ty;
        let msg_ty = ptypes.get(msg_list_ty).parameters[0];
        let timer_list_ty = ptypes.get(obs_ty).cases[0].fields[6].ty;
        let timer_ty = ptypes.get(timer_list_ty).parameters[0];
        let ev_list_ty = ptypes.get(obs_ty).cases[0].fields[7].ty;
        let ev_ty = ptypes.get(ev_list_ty).parameters[0];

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

        let h = proc.heap();
        let stats_val = h
            .make_case(
                ptypes,
                stats_ty,
                0,
                vec![
                    Value::Int(self.service.sequence() as i64),
                    Value::Int(self.service.snapshot_sequence() as i64),
                    Value::Int(self.service.encoded_sequence() as i64),
                    h.alloc_text(elapsed_us.to_string()).ok()?,
                    Value::Int(heap_used as i64),
                    Value::Int(heap_peak as i64),
                    Value::Int(heap_limit as i64),
                    Value::Int(stack_limit as i64),
                    Value::Int(self.service.encoded_state().len() as i64),
                    Value::Int(diagnostic_scratch as i64),
                    Value::Int(self.service.supervisor().failures.len() as i64),
                    Value::Int(self.service.supervisor().restarts.len() as i64),
                    Value::Bool(!self.service.is_stopped()),
                    Value::Bool(true),
                    Value::Int(MO_LIMIT_SERVICE_FAILURE_WINDOW_US as i64),
                    Value::Int(MO_LIMIT_SERVICE_RESTART_WINDOW_US as i64),
                    Value::Int(self.service.timers().len() as i64),
                    Value::Int(stack_limit as i64),
                    Value::Int(pinned_export_bytes as i64),
                    Value::Int(retained_failures),
                    h.alloc_text(evicted_kinds.to_string()).ok()?,
                ],
            )
            .ok()?;

        let mailbox_val = h.alloc_list(VecDeque::new()).ok()?;

        let timer_count = self.service.timers().len();
        let first = (offset.max(0) as usize).min(timer_count);
        let last = timer_count.min(first + MO_LIMIT_MCP_VIEW_TIMERS as usize);
        let mut timer_vals = VecDeque::with_capacity(last - first);
        for (slot, def) in self.service.timers()[first..last]
            .iter()
            .zip(&svc_def.timers[first..last])
        {
            let tname = bounded_view_name(svc_file.function_name(def.function));
            let tv = h
                .make_case(
                    ptypes,
                    timer_ty,
                    0,
                    vec![
                        h.alloc_text(tname).ok()?,
                        h.alloc_text(slot.interval_us.to_string()).ok()?,
                        h.alloc_text(slot.next_due_us.to_string()).ok()?,
                        Value::Bool(false),
                    ],
                )
                .ok()?;
            timer_vals.push_back(tv);
        }
        let timers_val = h.alloc_list(timer_vals).ok()?;

        let mut ev_vals = VecDeque::with_capacity(self.service.event_log().len());
        for ev in self.service.event_log() {
            let ev_val = h
                .make_case(
                    ptypes,
                    ev_ty,
                    0,
                    vec![
                        h.alloc_text(ev.number.to_string()).ok()?,
                        h.alloc_text(ev.kind.to_string()).ok()?,
                        h.alloc_text(ev.reason.clone()).ok()?,
                        h.alloc_text(bounded_view_name(&ev.handler_name)).ok()?,
                        Value::Int(ev.wall_us),
                        h.alloc_text(ev.elapsed_us.to_string()).ok()?,
                        h.alloc_text(ev.record_id.to_string()).ok()?,
                        h.alloc_text(ev.record_unavailable.clone()).ok()?,
                    ],
                )
                .ok()?;
            ev_vals.push_back(ev_val);
        }
        let events_val = h.alloc_list(ev_vals).ok()?;

        let mut log_vals = VecDeque::with_capacity(self.service.recent_log().len());
        for entry in self.service.recent_log() {
            let arg_total: usize = entry.argument_bytes.iter().map(|&n| n as usize).sum();
            let lv = h
                .make_case(
                    ptypes,
                    msg_ty,
                    0,
                    vec![
                        h.alloc_text(bounded_view_name(&entry.name)).ok()?,
                        Value::Bool(entry.timer),
                        Value::Int(entry.arrival),
                        h.alloc_text(entry.sequence.to_string()).ok()?,
                        Value::Int(arg_total as i64),
                        Value::Bool(true),
                    ],
                )
                .ok()?;
            log_vals.push_back(lv);
        }
        let log_val = h.alloc_list(log_vals).ok()?;

        let source_hex = self
            .upgrade
            .as_ref()
            .and_then(|u| u.active_program.as_ref())
            .map(|p| hex_encode(&p.source))
            .unwrap_or_default();

        let obs_val = h
            .make_case(
                ptypes,
                obs_ty,
                0,
                vec![
                    h.alloc_text(svc_name).ok()?,
                    h.alloc_text(program_num).ok()?,
                    h.alloc_text(build_hex).ok()?,
                    h.alloc_text(build_label).ok()?,
                    stats_val,
                    mailbox_val,
                    timers_val,
                    events_val,
                    log_val,
                    h.alloc_text(elapsed_us.to_string()).ok()?,
                    h.alloc_text(source_hex).ok()?,
                ],
            )
            .ok()?;

        let state_bytes = if view_id == 1 {
            self.service.encoded_state().to_vec()
        } else {
            Vec::new()
        };
        let saved_val = h.alloc_bytes(state_bytes).ok()?;
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::View),
            vec![
                Value::Int(view_id),
                args_json,
                obs_val,
                saved_val,
                Value::Int(MO_LIMIT_MCP_VIEW_BYTES as i64),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        match out {
            Outcome::Returned(v) => Some(v),
            _ => None,
        }
    }

    fn build_export_view(
        &mut self,
        proc: &mut Process<'_>,
        args_json: Value,
        offset: i64,
        refused: &mut bool,
    ) -> Option<Value> {
        let (id_out, _) = proc.call_with_budget(
            self.fns.get(Pf::ExportId),
            vec![args_json.clone()],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let requested_id = match id_out {
            Outcome::Returned(v) => v.as_text().to_string(),
            _ => return None,
        };
        let (fid_out, _) = proc.call_with_budget(
            self.fns.get(Pf::FailureId),
            vec![args_json],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let failure_id = match fid_out {
            Outcome::Returned(v) => v.as_int().max(0) as u64,
            _ => return None,
        };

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

        let mut page_bytes = Vec::new();
        let mut meta_fields: Vec<String> = Vec::new();
        let mut complete = false;

        if error.is_empty() {
            let pin_opt = if failure_id == 0 {
                self.state_export.as_mut()
            } else {
                self.failure_export.as_mut()
            };
            let Some(pin) = pin_opt else {
                error = "export_released";
                *refused = true;
                return self.invoke_export_reply(proc, error, &meta_fields, &page_bytes);
            };
            if offset < 0 {
                error = "invalid_offset";
            } else if let Some((len, count)) = export_page_bounds(pin.bytes.len(), offset as usize)
            {
                let off = offset as usize;
                let slice = &pin.bytes[off..off + len];
                let hash = fnv1a(FNV_OFFSET, slice);
                let csum_hex = hex_encode(&hash.to_be_bytes());
                complete = off + len == pin.bytes.len();
                meta_fields = vec![
                    hex_encode(&pin.id),
                    pin.sequence.to_string(),
                    pin.encoded_sequence.to_string(),
                    off.to_string(),
                    pin.bytes.len().to_string(),
                    count.to_string(),
                    csum_hex,
                    if complete {
                        hex_encode(&pin.digest)
                    } else {
                        String::new()
                    },
                    if failure_id == 0 {
                        "state".to_string()
                    } else {
                        "failure".to_string()
                    },
                    failure_id.to_string(),
                ];
                page_bytes = slice.to_vec();
                pin.touched = now_us;
                let _ = MO_LIMIT_EXPORT_PAGE_BYTES;
            } else {
                error = "invalid_offset";
            }
        }

        *refused = !error.is_empty();
        let res = self.invoke_export_reply(proc, error, &meta_fields, &page_bytes);
        if res.is_some() && error.is_empty() && complete {
            if failure_id == 0 {
                self.state_export = None;
            } else {
                self.failure_export = None;
            }
        }
        res
    }

    fn invoke_export_reply(
        &self,
        proc: &mut Process<'_>,
        error: &str,
        meta_fields: &[String],
        page_bytes: &[u8],
    ) -> Option<Value> {
        let h = proc.heap();
        let err_val = h.alloc_text(error.to_string()).ok()?;
        let list_val = alloc_text_list(h, meta_fields).ok()?;
        let bytes_val = h.alloc_bytes(page_bytes.to_vec()).ok()?;
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::Export),
            vec![err_val, list_val, bytes_val],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        match out {
            Outcome::Returned(v) => Some(v),
            _ => None,
        }
    }

    fn build_failures_view(&self, proc: &mut Process<'_>, args_json: Value) -> Option<Value> {
        let (after_out, _) = proc.call_with_budget(
            self.fns.get(Pf::FailureAfter),
            vec![args_json.clone()],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let after = match after_out {
            Outcome::Returned(v) => v.as_int().max(0) as u64,
            _ => return None,
        };

        let (entries, omitted) = self.service.store().failure_catalog(after).ok()?;
        let mut flat: Vec<String> = Vec::new();
        let classes = ["defect", "work", "memory", "state_size"];

        for f in &entries {
            if let Some(rec) = read_failure_record(&f.message.bytes).filter(|r| r.id == f.id) {
                flat.push(f.id.to_string());
                flat.push(f.kind.clone());
                flat.push(rec.name);
                flat.push(rec.arrival.to_string());
                flat.push(f.state_bytes.to_string());
                flat.push(f.message.bytes.len().to_string());
                flat.push(rec.signature_version.to_string());
                flat.push(
                    classes
                        .get(rec.class as usize)
                        .copied()
                        .unwrap_or("defect")
                        .to_string(),
                );
                flat.push(rec.reason);
                flat.push(rec.limit);
                flat.push(rec.limit_value.to_string());
                flat.push(rec.function.to_string());
                flat.push(rec.file.to_string());
                flat.push(rec.start.to_string());
                flat.push(rec.end.to_string());
            } else {
                flat.push("0".to_string());
                flat.push(format!("record {} unreadable", f.id));
                flat.push(String::new());
                flat.push(String::new());
                flat.push("0".to_string());
                flat.push("0".to_string());
                for _ in 6..15 {
                    flat.push(String::new());
                }
            }
        }
        if omitted != 0 {
            flat.push("-1".to_string());
            flat.push(omitted.to_string());
            for _ in 2..15 {
                flat.push(String::new());
            }
        }

        let list_val = alloc_text_list(proc.heap(), &flat).ok()?;
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::FailureView),
            vec![args_json, list_val],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        match out {
            Outcome::Returned(v) => Some(v),
            _ => None,
        }
    }
}
