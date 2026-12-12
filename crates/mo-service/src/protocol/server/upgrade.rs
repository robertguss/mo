use super::*;

impl ProtocolServer {
    pub(super) fn dispatch_upgrade_tool(
        &mut self,
        idx: usize,
        proc: &mut Process<'_>,
        id_val: Value,
        kind: u32,
        args_json: Value,
    ) {
        let (ua_out, _) = proc.call_with_budget(
            self.fns.get(Pf::UpgradeArguments),
            vec![args_json],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        let fields: Vec<String> = match ua_out {
            Outcome::Returned(v) => v
                .as_list()
                .iter()
                .map(|x| x.as_text().to_string())
                .collect(),
            _ => {
                self.send_fallback(idx, "invalid_arguments", "none");
                return;
            }
        };
        if fields.len() != 9 {
            self.send_fallback(idx, "invalid_arguments", "none");
            return;
        }
        let (base_s, cand_s, total_s, mig_s, slot_s, _index_s, offset_s, bytes_s, force_purge_s) = (
            &fields[0], &fields[1], &fields[2], &fields[3], &fields[4], &fields[5], &fields[6],
            &fields[7], &fields[8],
        );

        let now_us = self.now.monotonic_us;
        let Some(ref mut up) = self.upgrade else {
            let mut r = UpgradeReport::default();
            r.refuse(
                ErrorCode::UpgradeSourceMismatch as u16,
                "upgrade",
                "live upgrades are not enabled on this server",
            );
            self.send_upgrade_report(idx, proc, id_val, &r, None, true);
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
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                }
                if up.job.is_some() {
                    report.refuse(
                        ErrorCode::UpgradeBusy as u16,
                        "busy",
                        "another upgrade commit is already in progress",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                }
                let (Some(base), Some(cand), Ok(total)) = (
                    hex_decode_exact::<32>(base_s),
                    hex_decode_exact::<32>(cand_s),
                    total_s.parse::<usize>(),
                ) else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "arguments",
                        "invalid upgrade open arguments",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                };
                report.candidate = Some(cand);
                if total == 0 || total as u64 > MO_LIMIT_BUNDLE_BYTES {
                    report.refuse(
                        ErrorCode::UpgradeBundleSize as u16,
                        "bundle",
                        "candidate bundle size exceeds MO_LIMIT_BUNDLE_BYTES",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                }
                let Some(ref active) = up.active_program else {
                    report.refuse(
                        ErrorCode::UpgradeSourceMismatch as u16,
                        "source",
                        "service has no recorded program; upgrade offline first",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                };
                match report.check_base(&active.source, &base, &cand) {
                    crate::upgrade::BaseCheck::AlreadyActive => {
                        self.send_upgrade_report(idx, proc, id_val, &report, None, false);
                        return;
                    }
                    crate::upgrade::BaseCheck::Proceed => {}
                    crate::upgrade::BaseCheck::StaleBase => {
                        self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                        return;
                    }
                }
                let Some(stage) = UploadStage::open(total) else {
                    report.refuse(
                        ErrorCode::UpgradeBundleSize as u16,
                        "bundle",
                        "candidate bundle size is invalid",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                };
                let mut slot_bytes = [0u8; 16];
                let _ = getrandom::fill(&mut slot_bytes);
                let slot_hex = hex_encode(&slot_bytes);
                let mig = (!mig_s.is_empty()).then(|| mig_s.clone());
                up.slot = Some(slot_hex.clone());
                up.base = base;
                up.candidate = cand;
                up.migration = mig.clone();
                up.stage = Some(stage);
                up.compiled_result = None;
                up.touched_us = now_us;

                let json = format!(
                    "{{\"version\":1,\"status\":\"open\",\"slot\":\"{slot_hex}\",\"base_source\":\"{}\",\"candidate_source\":\"{}\",\"total\":\"{total}\"}}",
                    hex_encode(&base),
                    hex_encode(&cand)
                );
                let text = format!("upgrade upload slot {slot_hex} opened ({total} bytes)");
                self.send_upgrade_raw(idx, proc, id_val, &json, &text, false);
            }
            2 => {
                if up.slot.as_deref() != Some(slot_s.as_str()) {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "unknown or expired upgrade upload slot",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                }
                let (Ok(offset), Some(data)) =
                    (offset_s.parse::<usize>(), decode_base64_vec(bytes_s))
                else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "page",
                        "invalid upgrade page offset or bytes",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                };
                let Some(ref mut stage) = up.stage else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "upload slot has no active stage",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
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
                            "{{\"version\":1,\"status\":\"accepted\",\"slot\":\"{slot_s}\",\"received\":\"{recvd}\",\"total\":\"{total}\",\"complete\":{complete}}}"
                        );
                        let text = format!("received {recvd}/{total} bytes");
                        self.send_upgrade_raw(idx, proc, id_val, &json, &text, false);
                    }
                    UploadPageStatus::Invalid => {
                        report.refuse(
                            ErrorCode::UpgradeInvalidValue as u16,
                            "page",
                            "upgrade page offset, size, or ordering is invalid",
                        );
                        self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    }
                }
            }
            3 => {
                if up.slot.as_deref() != Some(slot_s.as_str()) {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "unknown or expired upgrade upload slot",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                }
                if up.waiting_conn.is_some() {
                    report.refuse(
                        ErrorCode::UpgradeBusy as u16,
                        "busy",
                        "upgrade commit is already running",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
                    return;
                }
                let Some(ref stage) = up.stage else {
                    report.refuse(
                        ErrorCode::UpgradeInvalidValue as u16,
                        "slot",
                        "upload slot is empty",
                    );
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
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
                    self.send_upgrade_report(idx, proc, id_val, &report, None, true);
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
                    self.send_upgrade_report(idx, proc, id_val, &report, mig_copy.as_deref(), true);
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
                    self.send_upgrade_report(idx, proc, id_val, &report, mig_copy.as_deref(), true);
                    return;
                };
                if active.source != up.base {
                    up.slot = None;
                    up.stage = None;
                    up.migration = None;
                    up.compiled_result = None;
                    let _ = report.check_base(&active.source, &up.base, &up.candidate);
                    self.send_upgrade_report(idx, proc, id_val, &report, mig_copy.as_deref(), true);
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
                                proc,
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

                up.force_purge = force_purge_s == "true";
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

    pub(super) fn poll_upgrade(&mut self, drain_external: &mut dyn FnMut(&mut Self)) {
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

            fn commit(mut self) {
                self.sync.commit();
                self.active = false;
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
            Ok(cand_img) => {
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
                            migration.as_ref().map(|_| active.bundle.as_slice()),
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
                                                if let Ok((ch, dty, dval, cp, ca)) =
                                                    prepare_catalogs(
                                                        &self.protocol,
                                                        &self.fns,
                                                        self.service.image(),
                                                        self.service.service_index(),
                                                    )
                                                {
                                                    self._catalog_heap = ch;
                                                    self.descriptor_ty = dty;
                                                    self.descriptor_val = dval;
                                                    self.catalog_json_primary = cp;
                                                    self.catalog_json_admin = ca;
                                                }
                                                activated_prog = Some(cand_img.program.clone());
                                                if let Some(guard) = quiesce_guard {
                                                    guard.commit();
                                                }
                                                if let Some(ref sync) = upgrade_sync {
                                                    let deadline = std::time::Instant::now()
                                                        + std::time::Duration::from_micros(
                                                            MO_LIMIT_UPGRADE_QUIESCE_US,
                                                        );
                                                    while sync.poll_commit().is_none() {
                                                        if std::time::Instant::now() >= deadline {
                                                            break;
                                                        }
                                                        drain_external(self);
                                                    }
                                                }
                                                let elapsed =
                                                    now_us.saturating_sub(self.started_us);
                                                self.service.push_event_summary(ServiceEventSummary {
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
                                        });
                                                self.broadcast_list_changed();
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
        crate::binary::push_json_string(&mut rpc, text.trim_end_matches('\n'));
        rpc.push_str("}],\"structuredContent\":");
        rpc.push_str(&json);
        rpc.push_str(",\"isError\":");
        rpc.push_str(if refused { "true" } else { "false" });
        rpc.push_str("}}");
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
            rpc.len(),
            rpc
        );
        self.start_write(idx, http.into_bytes());
    }

    fn send_upgrade_report(
        &mut self,
        idx: usize,
        proc: &mut Process<'_>,
        id_val: Value,
        report: &UpgradeReport,
        migration: Option<&str>,
        refused: bool,
    ) {
        let json = report.to_json(migration);
        let text = report.to_text();
        self.send_upgrade_raw(
            idx,
            proc,
            id_val,
            &json,
            text.trim_end_matches('\n'),
            refused,
        );
    }

    fn send_upgrade_raw(
        &mut self,
        idx: usize,
        proc: &mut Process<'_>,
        id_val: Value,
        json: &str,
        text: &str,
        refused: bool,
    ) {
        let pfile = self.protocol.file();
        let ur_fn = &pfile.functions[self.fns.get(Pf::UpgradeReply) as usize];
        let (Ok(jv), Ok(tv)) = (
            proc.heap().alloc_text(json.to_string()),
            proc.heap().alloc_text(text.to_string()),
        ) else {
            self.send_fallback(idx, "response_limit", "none");
            return;
        };
        let (out, _) = proc.call_with_budget(
            self.fns.get(Pf::UpgradeReply),
            vec![
                id_val,
                jv,
                tv,
                Value::Bool(refused),
                Value::Int(MO_LIMIT_MCP_RESPONSE_BYTES as i64),
            ],
            MO_LIMIT_MCP_REQUEST_WORK,
        );
        match out {
            Outcome::Returned(v) if v.as_tag() == 1 => {
                if let Some(body) = choice_field(pfile, ur_fn.result_type, &v, 0) {
                    let s = body.as_text().to_string();
                    self.respond_http_text(idx, proc, 200, &s);
                } else {
                    self.send_fallback(idx, "response_limit", "none");
                }
            }
            _ => self.send_fallback(idx, "response_limit", "none"),
        }
    }
}
