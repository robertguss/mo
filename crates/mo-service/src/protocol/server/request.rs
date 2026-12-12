use super::*;

impl ProtocolServer {
    pub(super) fn read_headers(&mut self, idx: usize) {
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

        let mut proc = Process::new(
            &self.protocol,
            Limits {
                heap_size: MO_LIMIT_MCP_REQUEST_MEMORY as usize,
                ..Limits::default()
            },
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let Ok(byte_list) = alloc_byte_list(proc.heap(), &head_bytes) else {
            self.fail_http(idx, 413);
            return;
        };
        let ptypes = &self.protocol.file().types;
        let hdr_fn = &self.protocol.file().functions[self.fns.get(Pf::Headers) as usize];
        let limits_ty = hdr_fn.parameters[1].ty;
        let Ok(limits_val) = proc.heap().make_case(
            ptypes,
            limits_ty,
            0,
            vec![
                Value::Int(MO_LIMIT_MCP_HEADER_BYTES as i64),
                Value::Int(MO_LIMIT_MCP_LINE_BYTES as i64),
                Value::Int(MO_LIMIT_MCP_HEADER_FIELDS as i64),
            ],
        ) else {
            self.fail_http(idx, 500);
            return;
        };
        let (hdr_out, _) = proc.call_with_budget(
            self.fns.get(Pf::Headers),
            vec![byte_list.clone(), limits_val],
            MO_LIMIT_MCP_HEADER_WORK,
        );
        let head_val = match hdr_out {
            Outcome::Returned(v) if v.as_tag() == 0 => {
                let Some(inner) = choice_field(self.protocol.file(), hdr_fn.result_type, &v, 0)
                else {
                    self.fail_http(idx, 400);
                    return;
                };
                inner
            }
            Outcome::Returned(v) => {
                let prob = choice_field(self.protocol.file(), hdr_fn.result_type, &v, 0);
                let code = if prob.is_some_and(|p| p.as_tag() == 2) {
                    431
                } else {
                    400
                };
                self.fail_http(idx, code);
                return;
            }
            _ => {
                self.fail_http(idx, 400);
                return;
            }
        };

        let allowed = if admin {
            &self.admin_authorities
        } else {
            &self.authorities
        };
        let Ok(auth_list) = alloc_text_list(proc.heap(), allowed) else {
            self.fail_http(idx, 500);
            return;
        };
        let inspect_fn = &self.protocol.file().functions[self.fns.get(Pf::Inspect) as usize];
        let (insp_out, _) = proc.call_with_budget(
            self.fns.get(Pf::Inspect),
            vec![byte_list.clone(), head_val.clone(), auth_list],
            MO_LIMIT_MCP_HEADER_WORK,
        );
        let access_val = match insp_out {
            Outcome::Returned(v) if v.as_tag() == 0 => {
                let Some(a) = choice_field(self.protocol.file(), inspect_fn.result_type, &v, 0)
                else {
                    self.fail_http(idx, 400);
                    return;
                };
                a
            }
            Outcome::Returned(v) => {
                let code = choice_field(self.protocol.file(), inspect_fn.result_type, &v, 0)
                    .map_or(400, |c| c.as_int() as i32);
                self.fail_http(idx, code);
                return;
            }
            _ => {
                self.fail_http(idx, 400);
                return;
            }
        };

        let access_ty = ptypes.get(inspect_fn.result_type).cases[0].fields[0].ty;
        let bearer_opt = choice_field(self.protocol.file(), access_ty, &access_val, 0);
        let session_opt = choice_field(self.protocol.file(), access_ty, &access_val, 1);
        let is_stream = choice_field(self.protocol.file(), access_ty, &access_val, 2)
            .is_some_and(|v| v.as_bool());

        let bearer_ty = ptypes.get(access_ty).cases[0].fields[0].ty;
        let bearer_slice: &[u8] = match bearer_opt {
            Some(ref opt) if opt.as_tag() == 1 => {
                extract_span_bytes(self.protocol.file(), bearer_ty, opt, &head_bytes).unwrap_or(&[])
            }
            _ => &[],
        };
        let authed = if admin {
            true
        } else {
            self.listener.authenticate(bearer_slice)
        };
        if !authed {
            self.fail_http(idx, 401);
            return;
        }

        let session_ty = ptypes.get(access_ty).cases[0].fields[1].ty;
        let mut session_idx = None;
        if let Some(ref opt) = session_opt
            && opt.as_tag() == 1
        {
            let Some(sid_bytes) =
                extract_span_bytes(self.protocol.file(), session_ty, opt, &head_bytes)
            else {
                self.fail_http(idx, 400);
                return;
            };
            let found = self
                .sessions
                .iter()
                .position(|s| s.live && s.admin == admin && s.id.as_bytes() == sid_bytes);
            let Some(sidx) = found else {
                self.fail_http(idx, 404);
                return;
            };
            session_idx = Some(sidx);
        }

        if let Some(c) = self.connections[idx].as_mut() {
            c.authenticated = true;
            c.session_idx = session_idx;
        }

        if is_stream {
            let (sp_out, _) = proc.call_with_budget(
                self.fns.get(Pf::StreamPlan),
                vec![byte_list, head_val],
                MO_LIMIT_MCP_REQUEST_WORK,
            );
            let refused = match sp_out {
                Outcome::Returned(v) => v.as_int() as i32,
                _ => 400,
            };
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

        let plan_fn = &self.protocol.file().functions[self.fns.get(Pf::Plan) as usize];
        let (plan_out, _) = proc.call_with_budget(
            self.fns.get(Pf::Plan),
            vec![
                byte_list,
                head_val,
                Value::Int(MO_LIMIT_MCP_BODY_BYTES as i64),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let plan_val = match plan_out {
            Outcome::Returned(v) => v,
            _ => {
                self.fail_http(idx, 400);
                return;
            }
        };
        let ptag = plan_val.as_tag();
        if ptag == 0 {
            let code = choice_field(self.protocol.file(), plan_fn.result_type, &plan_val, 0)
                .map_or(400, |v| v.as_int() as i32);
            self.fail_http(idx, code);
            return;
        }

        let (fixed_len, send_continue, ver_field_idx) = if ptag == 1 {
            let len = choice_field(self.protocol.file(), plan_fn.result_type, &plan_val, 0)
                .map_or(0, |v| v.as_int().max(0) as usize);
            let sc = choice_field(self.protocol.file(), plan_fn.result_type, &plan_val, 1)
                .is_some_and(|v| v.as_bool());
            (Some(len), sc, 2usize)
        } else {
            let sc = choice_field(self.protocol.file(), plan_fn.result_type, &plan_val, 0)
                .is_some_and(|v| v.as_bool());
            (None, sc, 1usize)
        };
        let ver_opt_ty =
            ptypes.get(plan_fn.result_type).cases[ptag as usize].fields[ver_field_idx].ty;
        let ver_str = choice_field(
            self.protocol.file(),
            plan_fn.result_type,
            &plan_val,
            ver_field_idx,
        )
        .and_then(|opt| {
            if opt.as_tag() == 1 {
                choice_field(self.protocol.file(), ver_opt_ty, &opt, 0)
                    .map(|t| t.as_text().to_string())
            } else {
                None
            }
        });

        if let Some(c) = self.connections[idx].as_mut() {
            c.http_version_header = ver_str;
            c.body_fixed_remaining = fixed_len;
            c.body_chunked = fixed_len.is_none();
            c.input.clear();
            if send_continue {
                c.output = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
                c.write_offset = 0;
                c.phase = ConnPhase::Continue;
                if c.body_chunked {
                    c.chunk_buf = leftover;
                } else {
                    c.body = leftover;
                }
                return;
            }
            c.phase = ConnPhase::Body;
        }

        if !leftover.is_empty() {
            self.feed_body_bytes(idx, &leftover);
        } else if fixed_len == Some(0) {
            self.receive_body(idx);
        }
    }

    pub(super) fn write_continue(&mut self, idx: usize) {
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
                    let buffered = {
                        let Some(c) = self.connections[idx].as_mut() else {
                            return;
                        };
                        c.output.clear();
                        c.write_offset = 0;
                        c.phase = ConnPhase::Body;
                        if c.body_chunked {
                            std::mem::take(&mut c.chunk_buf)
                        } else {
                            std::mem::take(&mut c.body)
                        }
                    };
                    if !buffered.is_empty() {
                        self.feed_body_bytes(idx, &buffered);
                    } else if self.connections[idx]
                        .as_ref()
                        .is_some_and(|c| c.body_fixed_remaining == Some(0))
                    {
                        self.receive_body(idx);
                    }
                }
            }
            Err(ListenerStatus::Again) => {}
            Err(_) => self.close_conn(idx),
        }
    }

    pub(super) fn read_body(&mut self, idx: usize) {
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
            if let Some(rem) = c.body_fixed_remaining {
                let take = bytes.len().min(rem);
                if c.body.len() + take > MO_LIMIT_MCP_BODY_BYTES as usize {
                    self.fail_http(idx, 413);
                    return;
                }
                c.body.extend_from_slice(&bytes[..take]);
                c.body_fixed_remaining = Some(rem - take);
                rem - take == 0
            } else {
                c.chunk_buf.extend_from_slice(bytes);
                match decode_chunked_incremental(&mut c.chunk_buf, &mut c.body) {
                    Ok(done) => done,
                    Err(code) => {
                        self.fail_http(idx, code);
                        return;
                    }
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

        let body_text = match std::str::from_utf8(&body_bytes) {
            Ok(s) => s.to_string(),
            Err(_) => "{".to_string(),
        };

        let protocol = Rc::clone(&self.protocol);
        let mut proc = Process::new(
            &protocol,
            Limits {
                heap_size: MO_LIMIT_MCP_VIEW_MEMORY as usize,
                ..Limits::default()
            },
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let ptypes = &protocol.file().types;
        let recv_fn = &protocol.file().functions[self.fns.get(Pf::Receive) as usize];
        let ver_opt_ty = recv_fn.parameters[1].ty;
        let ver_val = match version_opt {
            Some(v) => {
                let Ok(tv) = proc.heap().alloc_text(v) else {
                    self.fail_http(idx, 413);
                    return;
                };
                let Ok(opt) = proc.heap().make_case(ptypes, ver_opt_ty, 1, vec![tv]) else {
                    self.fail_http(idx, 413);
                    return;
                };
                opt
            }
            None => {
                let Ok(opt) = proc.heap().make_case(ptypes, ver_opt_ty, 0, Vec::new()) else {
                    self.fail_http(idx, 413);
                    return;
                };
                opt
            }
        };
        let Ok(body_val) = proc.heap().alloc_text(body_text) else {
            self.fail_http(idx, 413);
            return;
        };
        let Ok(mo_ver_val) = proc.heap().alloc_text(PROTOCOL_VERSION_TEXT.to_string()) else {
            self.fail_http(idx, 413);
            return;
        };
        let catalog_val = if admin {
            self.catalog_json_admin.clone()
        } else {
            self.catalog_json_primary.clone()
        };

        let (recv_out, _) = proc.call_with_budget(
            self.fns.get(Pf::Receive),
            vec![
                body_val,
                ver_val,
                self.descriptor_val.clone(),
                catalog_val,
                mo_ver_val,
                Value::Bool(admin),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let action = match recv_out {
            Outcome::Returned(v) => v,
            _ => {
                self.fail_http(idx, 413);
                return;
            }
        };

        let action_ty = recv_fn.result_type;
        match action.as_tag() {
            0 => {
                let status = choice_field(self.protocol.file(), action_ty, &action, 0)
                    .map_or(200, |v| v.as_int() as i32);
                let body = choice_field(self.protocol.file(), action_ty, &action, 1)
                    .map_or_else(String::new, |v| v.as_text().to_string());
                self.respond_http_text(idx, &mut proc, status, &body);
            }
            3 => {
                let body = choice_field(self.protocol.file(), action_ty, &action, 0)
                    .map_or_else(String::new, |v| v.as_text().to_string());
                let Some(sess_id) = self.open_session(admin) else {
                    self.fail_http(idx, 503);
                    return;
                };
                let (Ok(bv), Ok(sv)) = (
                    proc.heap().alloc_text(body),
                    proc.heap().alloc_text(sess_id),
                ) else {
                    self.fail_http(idx, 413);
                    return;
                };
                let (out, _) = proc.call_with_budget(
                    self.fns.get(Pf::HttpSession),
                    vec![bv, sv],
                    MO_LIMIT_MCP_REQUEST_WORK,
                );
                match out {
                    Outcome::Returned(v) => self.start_write(idx, v.as_text().as_bytes().to_vec()),
                    _ => self.fail_http(idx, 413),
                }
            }
            1 => {
                let Some(request) = choice_field(self.protocol.file(), action_ty, &action, 0)
                else {
                    self.fail_http(idx, 500);
                    return;
                };
                let tool_idx = choice_field(self.protocol.file(), action_ty, &action, 1)
                    .map_or(0, |v| v.as_int() as u32);
                let Some(args_json) = choice_field(self.protocol.file(), action_ty, &action, 2)
                else {
                    self.fail_http(idx, 500);
                    return;
                };
                let req_ty = ptypes.get(action_ty).cases[1].fields[0].ty;
                let id_json = choice_field(self.protocol.file(), req_ty, &request, 0);
                let id_text = choice_field(self.protocol.file(), req_ty, &request, 1)
                    .map(|v| v.as_text().to_string());
                if let Some(c) = self.connections[idx].as_mut() {
                    c.request_id_json = id_text;
                }
                if !self.take_rate_token(admin) {
                    self.send_fallback(idx, "rate_limited", "none");
                    return;
                }
                let Some(id_val) = id_json else {
                    self.fail_http(idx, 500);
                    return;
                };
                self.dispatch_service_tool(idx, &mut proc, id_val, tool_idx, args_json);
            }
            2 => {
                let Some(request) = choice_field(self.protocol.file(), action_ty, &action, 0)
                else {
                    self.fail_http(idx, 500);
                    return;
                };
                let view_id = choice_field(self.protocol.file(), action_ty, &action, 1)
                    .map_or(0, |v| v.as_int());
                let Some(args_json) = choice_field(self.protocol.file(), action_ty, &action, 2)
                else {
                    self.fail_http(idx, 500);
                    return;
                };
                let offset = choice_field(self.protocol.file(), action_ty, &action, 3)
                    .map_or(0, |v| v.as_int());
                let req_ty = ptypes.get(action_ty).cases[2].fields[0].ty;
                let id_json = choice_field(self.protocol.file(), req_ty, &request, 0);
                let id_text = choice_field(self.protocol.file(), req_ty, &request, 1)
                    .map(|v| v.as_text().to_string());
                if let Some(c) = self.connections[idx].as_mut() {
                    c.request_id_json = id_text;
                }
                if !self.take_rate_token(admin) {
                    self.send_fallback(idx, "rate_limited", "none");
                    return;
                }
                let Some(id_val) = id_json else {
                    self.fail_http(idx, 500);
                    return;
                };

                let (uk_out, _) = proc.call_with_budget(
                    self.fns.get(Pf::UpgradeKind),
                    vec![Value::Int(view_id)],
                    MO_LIMIT_MCP_REQUEST_WORK,
                );
                let upgrade_kind = match uk_out {
                    Outcome::Returned(v) => v.as_int(),
                    _ => 0,
                };
                if upgrade_kind != 0 {
                    self.dispatch_upgrade_tool(
                        idx,
                        &mut proc,
                        id_val,
                        upgrade_kind as u32,
                        args_json,
                    );
                    return;
                }
                self.dispatch_operator_view(idx, &mut proc, id_val, view_id, args_json, offset);
            }
            _ => self.fail_http(idx, 500),
        }
    }
}
