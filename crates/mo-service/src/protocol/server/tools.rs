use super::*;

impl ProtocolServer {
    pub(super) fn dispatch_service_tool(
        &mut self,
        idx: usize,
        proc: &mut Process<'_>,
        id_val: Value,
        tool_idx: u32,
        args_json: Value,
    ) {
        let pfile = self.protocol.file();
        let desc_kinds = choice_field(pfile, self.descriptor_ty, &self.descriptor_val, 0);
        let desc_tools = choice_field(pfile, self.descriptor_ty, &self.descriptor_val, 1);
        let (Some(kinds_val), Some(tools_val)) = (desc_kinds, desc_tools) else {
            self.send_fallback(idx, "internal", "none");
            return;
        };
        let Some(tool_desc) = tools_val.as_list().get(tool_idx as usize).cloned() else {
            self.send_fallback(idx, "invalid_arguments", "none");
            return;
        };
        let tool_desc_ty = pfile
            .types
            .get(pfile.types.get(self.descriptor_ty).cases[0].fields[1].ty)
            .parameters[0];
        let Some(tool_fields_desc) = choice_field(pfile, tool_desc_ty, &tool_desc, 3) else {
            self.send_fallback(idx, "internal", "none");
            return;
        };

        let arg_fn = &pfile.functions[self.fns.get(Pf::Arguments) as usize];
        let (dec_out, _) = proc.call_with_budget(
            self.fns.get(Pf::Arguments),
            vec![
                kinds_val.clone(),
                tool_fields_desc,
                args_json,
                Value::Int(MO_LIMIT_MCP_VALUE_DEPTH as i64),
                Value::Int(MO_LIMIT_MCP_BIGINT_DIGITS as i64),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let decoded_list = match dec_out {
            Outcome::Returned(v) if v.as_tag() == 0 => {
                let Some(list) = choice_field(pfile, arg_fn.result_type, &v, 0) else {
                    self.send_fallback(idx, "invalid_arguments", "none");
                    return;
                };
                list
            }
            Outcome::Returned(_) => {
                self.send_fallback(idx, "invalid_arguments", "none");
                return;
            }
            _ => {
                self.send_fallback(idx, "work_limit", "none");
                return;
            }
        };

        let list_ty = pfile.types.get(arg_fn.result_type).cases[0].fields[0].ty;
        let value_ty = pfile.types.get(list_ty).parameters[0];

        let svc_file = self.service.file();
        let svc_def = self.service.service_def();
        let Some(tool_def) = svc_def.tools.get(tool_idx as usize) else {
            self.send_fallback(idx, "invalid_arguments", "none");
            return;
        };
        let arg_items: Vec<Value> = decoded_list.as_list().iter().cloned().collect();
        if arg_items.len() != tool_def.argument_types.len() {
            self.send_fallback(idx, "invalid_arguments", "none");
            return;
        }
        let temp_svc_heap = Heap::new(self.service.limits().heap_size);
        let mut work_left = MO_LIMIT_MCP_REQUEST_WORK;
        let mut encoded_args = Vec::with_capacity(arg_items.len());
        {
            let mut bridge = ValueBridge {
                protocol: &pfile.types,
                service: &svc_file.types,
                descriptor: svc_def,
                value_ty,
                work: Some(&mut work_left),
                node_limit: 0,
            };
            for (val, &aty) in arg_items.iter().zip(&tool_def.argument_types) {
                match bridge.unpack(&temp_svc_heap, aty, val, MO_LIMIT_MCP_BODY_BYTES as usize) {
                    Ok(sv) => {
                        let mut enc = Vec::new();
                        if mo_heap::saved::encode_value(&svc_file.types, aty, &sv, &mut enc)
                            .is_err()
                        {
                            self.send_fallback(idx, "memory_limit", "none");
                            return;
                        }
                        encoded_args.push(enc);
                    }
                    Err(ValueBridgeStatus::Invalid) => {
                        self.send_fallback(idx, "invalid_arguments", "none");
                        return;
                    }
                    Err(ValueBridgeStatus::Memory) => {
                        self.send_fallback(idx, "memory_limit", "none");
                        return;
                    }
                    Err(ValueBridgeStatus::Limit | ValueBridgeStatus::Ok) => {
                        self.send_fallback(idx, "work_limit", "none");
                        return;
                    }
                }
            }
        }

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
        let is_result = svc_file.types.get(cur_ty).kind == TypeKind::Choice
            && svc_file
                .types
                .get(cur_ty)
                .name
                .as_deref()
                .is_some_and(|n| n.starts_with("Result("));
        let (failed, cur_val) = if tool_def.read_only {
            let Ok(mut val) = decode_value(&temp_svc_heap, &svc_file.types, cur_ty, &reply_enc)
            else {
                self.send_fallback(idx, "response_limit", effect);
                return;
            };
            let failed = is_result && val.as_tag() == 1;
            if is_result {
                let tag = val.as_tag();
                let Some(inner) = choice_field(svc_file, cur_ty, &val, 0) else {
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

        let declared_tid = if failed {
            let err_opt_ty = pfile.types.get(tool_desc_ty).cases[0].fields[5].ty;
            choice_field(pfile, tool_desc_ty, &tool_desc, 5)
                .and_then(|opt| choice_field(pfile, err_opt_ty, &opt, 0))
                .unwrap_or(Value::Int(0))
        } else {
            choice_field(pfile, tool_desc_ty, &tool_desc, 4).unwrap_or(Value::Int(0))
        };

        let mut work_pack = MO_LIMIT_MCP_REQUEST_WORK;
        let packed = {
            let mut bridge = ValueBridge {
                protocol: &pfile.types,
                service: &svc_file.types,
                descriptor: svc_def,
                value_ty,
                work: Some(&mut work_pack),
                node_limit: MO_LIMIT_MCP_RESPONSE_NODES as usize,
            };
            match bridge.pack(
                proc.heap(),
                cur_ty,
                &cur_val,
                MO_LIMIT_MCP_RESPONSE_BYTES as usize,
            ) {
                Ok(v) => v,
                Err(_) => {
                    self.send_fallback(idx, "response_limit", effect);
                    return;
                }
            }
        };

        let enc_fn = &pfile.functions[self.fns.get(Pf::Encode) as usize];
        let (enc_out, _) = proc.call_with_budget(
            self.fns.get(Pf::Encode),
            vec![
                kinds_val,
                declared_tid,
                packed,
                Value::Int(MO_LIMIT_MCP_VALUE_DEPTH as i64),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let json_val = match enc_out {
            Outcome::Returned(v) if v.as_tag() == 0 => {
                let Some(j) = choice_field(pfile, enc_fn.result_type, &v, 0) else {
                    self.send_fallback(idx, "response_limit", effect);
                    return;
                };
                j
            }
            _ => {
                self.send_fallback(idx, "response_limit", effect);
                return;
            }
        };

        let tr_fn = &pfile.functions[self.fns.get(Pf::ToolReply) as usize];
        let (tr_out, _) = proc.call_with_budget(
            self.fns.get(Pf::ToolReply),
            vec![
                id_val,
                json_val,
                Value::Bool(failed),
                Value::Int(MO_LIMIT_MCP_RESPONSE_BYTES as i64),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let body_text = match tr_out {
            Outcome::Returned(v) if v.as_tag() == 1 => {
                let Some(b) = choice_field(pfile, tr_fn.result_type, &v, 0) else {
                    self.send_fallback(idx, "response_limit", effect);
                    return;
                };
                b.as_text().to_string()
            }
            _ => {
                self.send_fallback(idx, "response_limit", effect);
                return;
            }
        };
        self.respond_http_text(idx, proc, 200, &body_text);
    }
}
