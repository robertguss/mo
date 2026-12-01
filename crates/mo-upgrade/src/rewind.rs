//! Time-travel debugging sessions over `.motrace` flight recordings (`mo rewind`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mo_def::limits::{MO_LIMIT_TRACE_BYTES, MO_LIMIT_TRACE_CHECKPOINTS};
use mo_host::HostContext;
use mo_host::trace::{TraceFile, TraceKind, TraceOutcome, TracePlayer, decode_trace};
use mo_vm::rewind::{InspectedValue, StepSnapshot};
use mo_vm::{Image, Limits, Process};

use crate::trace_replay::{
    build_api_args, class_failed_side, class_matches, compile_entry, find_main_entry,
    find_wire_entry, recorded_class, replay_api, replay_main,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindState {
    pub entry_source: String,
    pub kind: String,
    pub total_steps: u64,
    pub current_step: u64,
    pub host_event_count: usize,
    pub outcome: String,
    pub snapshot: StepSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchVarResult {
    pub name: String,
    pub found: bool,
    pub step: u64,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub function_name: String,
    pub span: Option<(String, u32, u32)>,
    pub host_events_consumed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyFixResult {
    pub verdict: String,
    pub before_outcome: String,
    pub after_outcome: String,
    pub events_consumed: usize,
    pub diagnostics: Vec<String>,
}

pub struct RewindSession {
    trace: TraceFile,
    entry_path: PathBuf,
    library: Option<PathBuf>,
    image: Image,
    total_steps: u64,
    current_step: u64,
    cache: BTreeMap<u64, StepSnapshot>,
}

fn outcome_text(outcome: &TraceOutcome) -> String {
    match outcome {
        TraceOutcome::Returned(r) => format!("returned: {r}"),
        TraceOutcome::Failed { reason, .. } => format!("failed: {reason}"),
        TraceOutcome::Stopped { reason, .. } => format!("stopped: {reason}"),
        TraceOutcome::HttpResponse { status, .. } => format!("http {status}"),
    }
}

fn kind_text(kind: TraceKind) -> &'static str {
    match kind {
        TraceKind::Main => "main",
        TraceKind::ApiRequest => "api-request",
        TraceKind::DisplaySession => "display-session",
        TraceKind::TestFailure => "test-failure",
    }
}

fn os_path_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

impl RewindSession {
    pub fn open(trace_path: &Path, library: Option<&Path>) -> Result<Self, String> {
        let bytes = crate::rehearse::read_bounded_regular_file(trace_path, MO_LIMIT_TRACE_BYTES)
            .ok_or_else(|| format!("could not read {}", trace_path.display()))?;
        let trace = decode_trace(&bytes).map_err(|m| format!("{}: {m}", trace_path.display()))?;
        let entry_path = os_path_bytes(trace.entry_source.as_bytes());
        let entry_bytes = trace.entry_source.as_bytes().to_vec();
        let mut sink = std::io::sink();
        let (image, _wire) = compile_entry(&entry_bytes, library, &mut sink)?;
        let mut session = Self {
            trace,
            entry_path,
            library: library.map(Path::to_path_buf),
            image,
            total_steps: 0,
            current_step: 0,
            cache: BTreeMap::new(),
        };
        let (snap, _) = session.run_to(u64::MAX, None)?;
        session.total_steps = snap.step;
        session.current_step = snap.step;
        session.store_cache(snap);
        Ok(session)
    }

    fn store_cache(&mut self, snap: StepSnapshot) {
        let step = snap.step;
        self.cache.insert(step, snap);
        while self.cache.len() > MO_LIMIT_TRACE_CHECKPOINTS as usize {
            let current = self.current_step;
            let furthest = self
                .cache
                .keys()
                .copied()
                .max_by_key(|s| s.abs_diff(current))
                .unwrap_or(0);
            self.cache.remove(&furthest);
        }
    }

    fn run_to(
        &self,
        step: u64,
        inspect_target: Option<(&str, Option<&str>)>,
    ) -> Result<(StepSnapshot, Option<InspectedValue>), String> {
        let player = TracePlayer::new(self.trace.events.clone());
        let events_total = self.trace.events.len();
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        host.set_trace_player(player.clone());
        let mut proc = Process::new(&self.image, Limits::default(), host);
        let (mut snap, inspected) = match self.trace.kind {
            TraceKind::Main => {
                let Some(main_fn) = find_main_entry(&self.image) else {
                    return Err("the entry module has no main function".to_string());
                };
                let (_outcome, _used, snap, inspected) =
                    proc.call_main_to_step(main_fn, step, inspect_target);
                let snap = snap.ok_or_else(|| "rewind capture failed".to_string())?;
                (snap, inspected)
            }
            TraceKind::ApiRequest => {
                let Some(wire_fn) = find_wire_entry(&self.image) else {
                    return Err("the entry module declares no api block".to_string());
                };
                let Some(req) = self.trace.http_request.clone() else {
                    return Err("api trace holds no request".to_string());
                };
                let args = build_api_args(&mut proc, &self.image, wire_fn, &req)?;
                let (_outcome, _used, snap, inspected) =
                    proc.call_to_step(wire_fn, args, step, inspect_target);
                let snap = snap.ok_or_else(|| "rewind capture failed".to_string())?;
                (snap, inspected)
            }
            other => {
                return Err(format!("trace kind {other:?} is not supported yet"));
            }
        };
        snap.host_events_consumed = player.events_consumed().min(events_total);
        Ok((snap, inspected))
    }

    fn snapshot_at(&mut self, step: u64) -> Result<StepSnapshot, String> {
        let step = step.min(self.total_steps);
        if let Some(snap) = self.cache.get(&step) {
            return Ok(snap.clone());
        }
        let (snap, _) = self.run_to(step, None)?;
        self.store_cache(snap.clone());
        Ok(snap)
    }

    pub fn state(&mut self) -> Result<RewindState, String> {
        let snapshot = self.snapshot_at(self.current_step)?;
        Ok(RewindState {
            entry_source: self.trace.entry_source.clone(),
            kind: kind_text(self.trace.kind).to_string(),
            total_steps: self.total_steps,
            current_step: self.current_step,
            host_event_count: self.trace.events.len(),
            outcome: outcome_text(&self.trace.outcome),
            snapshot,
        })
    }

    pub fn goto(&mut self, step: u64) -> Result<StepSnapshot, String> {
        let step = step.min(self.total_steps);
        self.current_step = step;
        self.snapshot_at(step)
    }

    pub fn back(&mut self, steps: u64) -> Result<StepSnapshot, String> {
        let target = self.current_step.saturating_sub(steps);
        self.goto(target)
    }

    pub fn inspect(
        &mut self,
        name: &str,
        field_path: Option<&str>,
    ) -> Result<InspectedValue, String> {
        let target = self.current_step.min(self.total_steps);
        let (snap, inspected) = self.run_to(target, Some((name, field_path)))?;
        if let Some(v) = inspected {
            return Ok(v);
        }
        if snap.finished && target > 0 {
            let (_, inspected) = self.run_to(target - 1, Some((name, field_path)))?;
            if let Some(v) = inspected {
                return Ok(v);
            }
        }
        Err(format!("no live local named {name} at step {target}"))
    }

    pub fn watch_var(
        &mut self,
        name: &str,
        before_step: Option<u64>,
    ) -> Result<WatchVarResult, String> {
        let end = before_step
            .unwrap_or(self.current_step)
            .min(self.total_steps);
        let end_snap = self.snapshot_at(end)?;
        let target_val = end_snap
            .locals
            .iter()
            .find(|l| l.name == name)
            .map(|l| l.value.clone());
        let val_at = |session: &mut Self, step: u64| -> Result<Option<String>, String> {
            let snap = session.snapshot_at(step)?;
            Ok(snap
                .locals
                .iter()
                .find(|l| l.name == name)
                .map(|l| l.value.clone()))
        };
        if target_val.is_none() {
            return Ok(WatchVarResult {
                name: name.to_string(),
                found: false,
                step: end,
                old_value: None,
                new_value: None,
                function_name: end_snap.function_name.clone(),
                span: end_snap.span.clone(),
                host_events_consumed: end_snap.host_events_consumed,
            });
        }
        let mut delta = 1u64;
        let mut lo_step = loop {
            let probe = end.saturating_sub(delta);
            let v = val_at(self, probe)?;
            if v != target_val || probe == 0 {
                break probe;
            }
            delta = delta.saturating_mul(2);
        };
        let mut hi_step = end;
        while lo_step + 1 < hi_step {
            let mid = (lo_step + hi_step) / 2;
            if val_at(self, mid)? != target_val {
                lo_step = mid;
            } else {
                hi_step = mid;
            }
        }
        let change_step = hi_step;
        let before = self.snapshot_at(change_step.saturating_sub(1))?;
        let after = self.snapshot_at(change_step)?;
        Ok(WatchVarResult {
            name: name.to_string(),
            found: true,
            step: change_step,
            old_value: before
                .locals
                .iter()
                .find(|l| l.name == name)
                .map(|l| l.value.clone()),
            new_value: after
                .locals
                .iter()
                .find(|l| l.name == name)
                .map(|l| l.value.clone()),
            function_name: after.function_name.clone(),
            span: after.span.clone(),
            host_events_consumed: after.host_events_consumed,
        })
    }

    pub fn verify_fix(
        &self,
        candidate_source: Option<&str>,
        candidate_path: Option<&Path>,
    ) -> VerifyFixResult {
        let cleanup_dir;
        let entry_bytes: Vec<u8> = match (candidate_source, candidate_path) {
            (Some(source), _) => {
                let parent = self
                    .entry_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                let dir = std::env::temp_dir().join(format!(
                    "mo-rewind-verify-{}-{}",
                    std::process::id(),
                    self.total_steps
                ));
                let _ = std::fs::remove_dir_all(&dir);
                if std::fs::create_dir_all(&dir).is_err() {
                    return VerifyFixResult {
                        verdict: "compile_error".to_string(),
                        before_outcome: outcome_text(&self.trace.outcome),
                        after_outcome: String::new(),
                        events_consumed: 0,
                        diagnostics: vec!["could not create a scratch directory".to_string()],
                    };
                }
                if let Ok(entries) = std::fs::read_dir(&parent) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().is_some_and(|x| x == "mo")
                            && path != self.entry_path
                            && let Some(name) = path.file_name()
                        {
                            let _ = std::fs::copy(&path, dir.join(name));
                        }
                    }
                }
                let file_name = self
                    .entry_path
                    .file_name()
                    .map(std::ffi::OsStr::to_owned)
                    .unwrap_or_else(|| "main.mo".into());
                let target = dir.join(file_name);
                if std::fs::write(&target, source).is_err() {
                    let _ = std::fs::remove_dir_all(&dir);
                    return VerifyFixResult {
                        verdict: "compile_error".to_string(),
                        before_outcome: outcome_text(&self.trace.outcome),
                        after_outcome: String::new(),
                        events_consumed: 0,
                        diagnostics: vec!["could not write the candidate source".to_string()],
                    };
                }
                cleanup_dir = Some(dir);
                target.as_os_str().as_encoded_bytes().to_vec()
            }
            (None, Some(path)) => {
                cleanup_dir = None;
                path.as_os_str().as_encoded_bytes().to_vec()
            }
            (None, None) => {
                return VerifyFixResult {
                    verdict: "compile_error".to_string(),
                    before_outcome: outcome_text(&self.trace.outcome),
                    after_outcome: String::new(),
                    events_consumed: 0,
                    diagnostics: vec!["no candidate given".to_string()],
                };
            }
        };
        let result = self.verify_fix_compiled(&entry_bytes);
        if let Some(dir) = cleanup_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        result
    }

    fn verify_fix_compiled(&self, entry_bytes: &[u8]) -> VerifyFixResult {
        let mut diag_text = Vec::new();
        let compiled = {
            let mut buf = Vec::new();
            let result = compile_entry(entry_bytes, self.library.as_deref(), &mut buf);
            if !buf.is_empty() {
                diag_text.push(String::from_utf8_lossy(&buf).into_owned());
            }
            result
        };
        let before = outcome_text(&self.trace.outcome);
        let (image, _wire) = match compiled {
            Ok(pair) => pair,
            Err(msg) => {
                diag_text.push(msg);
                return VerifyFixResult {
                    verdict: "compile_error".to_string(),
                    before_outcome: before,
                    after_outcome: String::new(),
                    events_consumed: 0,
                    diagnostics: diag_text,
                };
            }
        };
        let player = TracePlayer::new(self.trace.events.clone());
        let run = match self.trace.kind {
            TraceKind::Main => replay_main(&image, player),
            TraceKind::ApiRequest => match self.trace.http_request.clone() {
                Some(req) => replay_api(&image, player, &req),
                None => {
                    return VerifyFixResult {
                        verdict: "compile_error".to_string(),
                        before_outcome: before,
                        after_outcome: String::new(),
                        events_consumed: 0,
                        diagnostics: vec!["api trace holds no request".to_string()],
                    };
                }
            },
            other => {
                return VerifyFixResult {
                    verdict: "compile_error".to_string(),
                    before_outcome: before,
                    after_outcome: String::new(),
                    events_consumed: 0,
                    diagnostics: vec![format!("trace kind {other:?} is not supported yet")],
                };
            }
        };
        let run = match run {
            Ok(r) => r,
            Err(msg) => {
                return VerifyFixResult {
                    verdict: "compile_error".to_string(),
                    before_outcome: before,
                    after_outcome: String::new(),
                    events_consumed: 0,
                    diagnostics: vec![msg],
                };
            }
        };
        let recorded = recorded_class(&self.trace);
        let verdict = if class_failed_side(&recorded) {
            if class_failed_side(&run.class) {
                "still_fails"
            } else {
                "fixed"
            }
        } else if class_matches(&recorded, &run.class) {
            "reproduced"
        } else {
            "diverged"
        };
        let after = format!("{:?}", run.class);
        VerifyFixResult {
            verdict: verdict.to_string(),
            before_outcome: before,
            after_outcome: after,
            events_consumed: run.events_consumed,
            diagnostics: diag_text,
        }
    }
}
