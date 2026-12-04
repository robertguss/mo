//! Time-travel debugging sessions over `.motrace` flight recordings (`mo rewind`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mo_def::limits::{MO_LIMIT_TRACE_BYTES, MO_LIMIT_TRACE_CHECKPOINTS};
use mo_host::HostContext;
use mo_host::trace::{TraceFile, TraceKind, TraceOutcome, TracePlayer, decode_trace};
use mo_vm::rewind::{
    InspectedValue, RewindEntry, RewindRun, RewindValue, StepSnapshot, VmCheckpoint,
};
use mo_vm::{Image, Limits, Process};

use crate::trace_replay::{
    build_api_args, class_failed_side, class_matches, compile_entry, compile_trace_source,
    find_main_entry, find_wire_entry, recorded_class, replay_api, replay_main,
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
    checkpoints: BTreeMap<u64, VmCheckpoint>,
    player: TracePlayer,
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

fn same_value(
    types: &mo_bytecode::types::TypeTable,
    left: Option<&RewindValue>,
    right: Option<&RewindValue>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.ty == right.ty
                && mo_heap::equal::value_equal(
                    types,
                    left.hash_key,
                    left.ty,
                    &left.value,
                    &right.value,
                )
        }
        (None, None) => true,
        _ => false,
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
        let (image, _wire) = compile_trace_source(
            &entry_bytes,
            &trace.source_bundle,
            library,
            trace.kind == TraceKind::TestFailure,
            &mut sink,
        )?;
        let limit = trace.total_steps;
        let player = TracePlayer::new(trace.events.clone());
        let mut session = Self {
            trace,
            entry_path,
            library: library.map(Path::to_path_buf),
            image,
            total_steps: limit,
            current_step: 0,
            cache: BTreeMap::new(),
            checkpoints: BTreeMap::new(),
            player,
        };
        let interval = (limit / MO_LIMIT_TRACE_CHECKPOINTS).max(1024);
        let mut target = 0;
        loop {
            let run = session.run_to(target, None)?;
            let snap = run
                .snapshot
                .ok_or_else(|| "rewind capture failed".to_string())?;
            if snap.finished || target == limit {
                session.total_steps = snap.step;
                session.current_step = snap.step;
                session.store_cache(snap);
                break;
            }
            if let Some(checkpoint) = run.checkpoint {
                if session.checkpoints.len() == MO_LIMIT_TRACE_CHECKPOINTS as usize {
                    let oldest = session.checkpoints.keys().nth(1).copied();
                    if let Some(oldest) = oldest {
                        session.checkpoints.remove(&oldest);
                    }
                }
                session.checkpoints.insert(target, checkpoint);
            }
            target = target.saturating_add(interval).min(limit);
        }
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
    ) -> Result<RewindRun, String> {
        let player = self
            .player
            .fork_at(0)
            .ok_or_else(|| "cannot start the trace player".to_string())?;
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        host.set_trace_player(player);
        let limits = Limits {
            heap_size: usize::MAX,
            ..Limits::default()
        };
        let mut process = Process::new(&self.image, limits, host);
        let entry = if let Some((_, checkpoint)) = self.checkpoints.range(..=step).next_back() {
            RewindEntry::Checkpoint(checkpoint)
        } else {
            match self.trace.kind {
                TraceKind::Main => RewindEntry::Main(
                    find_main_entry(&self.image)
                        .ok_or_else(|| "the entry module has no main function".to_string())?,
                ),
                TraceKind::ApiRequest => {
                    let wire = find_wire_entry(&self.image)
                        .ok_or_else(|| "the entry module declares no api block".to_string())?;
                    let request = self
                        .trace
                        .http_request
                        .as_ref()
                        .ok_or_else(|| "api trace holds no request".to_string())?;
                    RewindEntry::Call(
                        wire,
                        build_api_args(&mut process, &self.image, wire, request)?,
                    )
                }
                TraceKind::TestFailure => {
                    let args =
                        crate::trace_replay::test_args(&mut process, &self.image, &self.trace)?;
                    RewindEntry::Call(self.trace.entry_fn, args)
                }
                TraceKind::DisplaySession => {
                    return Err("display session rewind is unavailable".to_string());
                }
            }
        };
        Ok(process.rewind_to(entry, step, self.trace.total_steps, inspect_target))
    }

    fn snapshot_at(&mut self, step: u64) -> Result<StepSnapshot, String> {
        let step = step.min(self.total_steps);
        if let Some(snap) = self.cache.get(&step) {
            return Ok(snap.clone());
        }
        let snap = self
            .run_to(step, None)?
            .snapshot
            .ok_or_else(|| "rewind capture failed".to_string())?;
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
        let run = self.run_to(target, Some((name, field_path)))?;
        if let Some(v) = run.inspected {
            return Ok(v);
        }
        if run.snapshot.is_some_and(|snap| snap.finished) && target > 0 {
            let run = self.run_to(target - 1, Some((name, field_path)))?;
            if let Some(v) = run.inspected {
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
        let target_val = self.run_to(end, Some((name, None)))?.value;
        let val_at = |session: &Self, step: u64| -> Result<Option<RewindValue>, String> {
            Ok(session.run_to(step, Some((name, None)))?.value)
        };
        let same = |value: Option<RewindValue>| {
            same_value(
                &self.image.file().types,
                value.as_ref(),
                target_val.as_ref(),
            )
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
            if !same(v) || probe == 0 {
                break probe;
            }
            delta = delta.saturating_mul(2);
        };
        let mut hi_step = end;
        while lo_step + 1 < hi_step {
            let mid = (lo_step + hi_step) / 2;
            if !same(val_at(self, mid)?) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use mo_host::trace::{TraceRecorder, encode_trace};
    use mo_service::binary::bundle::{BundleFile, write_bundle};

    #[test]
    fn watch_compares_values_larger_than_the_print_budget() -> Result<(), Box<dyn std::error::Error>>
    {
        let entry = "main.mo";
        let (bundle, _) = write_bundle(
            entry,
            &[BundleFile {
                path: entry.to_string(),
                content: b"module Main\n\nfn main() : Int\n  texts = [\"a\"]\n  texts.size\nend\n"
                    .to_vec(),
            }],
        )
        .ok_or("could not bundle fixture")?;
        let (image, _) =
            compile_trace_source(entry.as_bytes(), &bundle, None, false, &mut std::io::sink())?;
        let types = &image.file().types;
        let main = image
            .file()
            .functions
            .iter()
            .find(|function| image.file().string(function.name) == "Main.main")
            .ok_or("missing main function body")?;
        let ty = main
            .register_types
            .iter()
            .copied()
            .find(|ty| types.get(*ty).kind == mo_bytecode::TypeKind::List)
            .ok_or("missing list type")?;
        let process = Process::new(
            &image,
            Limits::default(),
            HostContext::stdio(Vec::new(), Vec::new()),
        );
        let heap = process.heap();
        let build = |suffix: &str| -> Result<RewindValue, mo_heap::HeapError> {
            let text = heap.alloc_text(format!("{}{suffix}", "a".repeat(5000)))?;
            Ok(RewindValue {
                ty,
                value: heap.alloc_list([text].into())?,
                hash_key: heap.hash_key(),
            })
        };
        let left = build("x").map_err(|_| "fixture allocation failed")?;
        let right = build("y").map_err(|_| "fixture allocation failed")?;
        assert!(mo_heap::print::value_print_bounded(types, ty, &left.value, true, 4096).is_none());
        assert!(mo_heap::print::value_print_bounded(types, ty, &right.value, true, 4096).is_none());
        assert!(same_value(types, Some(&left), Some(&left)));
        assert!(!same_value(types, Some(&left), Some(&right)));
        Ok(())
    }

    #[test]
    fn checkpoint_seeks_match_cold_replay() -> Result<(), Box<dyn std::error::Error>> {
        let source = br#"module Main

struct Counter
  count: Int
  label: Text
end

fn main(console: Console) : Int
  var state = Counter(count: 0, label: "counter")
  for i in 0..300
    state = Counter(count: state.count + i, label: state.label)
    if i % 100 == 0
      console.print(state.label)
    end
  end
  assert state.count == 0
  0
end
"#;
        let entry = "main.mo";
        let (bundle, digest) = write_bundle(
            entry,
            &[BundleFile {
                path: entry.to_string(),
                content: source.to_vec(),
            }],
        )
        .ok_or("could not bundle fixture")?;
        let (image, _) =
            compile_trace_source(entry.as_bytes(), &bundle, None, false, &mut std::io::sink())?;
        let entry_fn = find_main_entry(&image).ok_or("missing entry")?;
        let recorder = TraceRecorder::new(
            TraceKind::Main,
            entry.to_string(),
            digest,
            entry_fn,
            Vec::new(),
            Vec::new(),
            None,
        );
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        host.set_trace_recorder(recorder.clone());
        let mut process = Process::new(&image, Limits::default(), host);
        let (_, steps) = process.call_main_counted(entry_fn, Some(u64::MAX));
        assert!(steps > 4096, "{steps}");
        let mut trace = recorder.finish(
            TraceOutcome::Stopped {
                reason: "stop".to_string(),
                detail: None,
                frames: Vec::new(),
            },
            steps,
        );
        trace.source_bundle = bundle;
        let dir = std::env::temp_dir().join(format!("mo-checkpoint-seeks-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("state.motrace");
        mo_host::trace_file::write_recording(&path, &encode_trace(&trace)?)?;
        let mut warm = RewindSession::open(&path, None)?;
        let mut cold = RewindSession::open(&path, None)?;
        cold.checkpoints.clear();
        cold.cache.clear();
        assert!(warm.checkpoints.len() > 4);
        for target in [steps, 2931, 1040, 2047, 2048, steps - 4, 1150, 64] {
            assert_eq!(warm.goto(target)?, cold.goto(target)?);
            assert_eq!(warm.back(13)?, cold.back(13)?);
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
