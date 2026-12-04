use std::path::PathBuf;
use std::sync::Arc;

use mo_base::DiagBag;
use mo_bytecode::{BytecodeFile, TypeKind};
use mo_heap::Value;
use mo_host::HostContext;
use mo_host::trace::{
    TraceFile, TraceKind, TraceOutcome, TraceRecorder, encode_trace, redact_trace_for_export,
};
use mo_vm::Defect;

use crate::{Observation, TestOutcome, test_report_error};

#[derive(Debug, Clone)]
pub struct TestRecording {
    directory: PathBuf,
    entry_source: String,
    bundle: Arc<Vec<u8>>,
    pub(crate) digest: [u8; 32],
}

impl TestRecording {
    pub fn new(directory: PathBuf, entry_source: String, bundle: Vec<u8>) -> Self {
        Self {
            directory,
            entry_source,
            bundle: Arc::new(bundle),
            digest: [0; 32],
        }
    }

    pub(crate) fn start(&self, function: u32, host: &mut HostContext) -> TraceRecorder {
        let recorder = TraceRecorder::new(
            TraceKind::TestFailure,
            self.entry_source.clone(),
            self.digest,
            function,
            Vec::new(),
            Vec::new(),
            None,
        );
        host.set_trace_recorder(recorder.clone());
        recorder
    }

    pub(crate) fn write(
        &self,
        mut trace: TraceFile,
        file: &BytecodeFile,
        args: &[Value],
        observation: &Observation,
        diags: &mut DiagBag,
    ) {
        let result = (|| {
            let function = &file.functions[trace.entry_fn as usize];
            if function.parameters.len() != args.len() {
                return Err("recorded test arguments do not match the entry function".to_string());
            }
            for (param, value) in function.parameters.iter().zip(args) {
                let mut bytes = Vec::new();
                if file.types.get(param.ty).kind != TypeKind::Capability {
                    mo_heap::saved::encode_value(&file.types, param.ty, value, &mut bytes)
                        .map_err(|err| format!("could not encode counterexample input: {err:?}"))?;
                }
                trace.initial_args.push(bytes);
            }
            trace.source_bundle.clone_from(&self.bundle);
            let trace = redact_trace_for_export(trace)
                .ok_or_else(|| "test trace cannot be safely redacted".to_string())?;
            let bytes = encode_trace(&trace.trace)?;
            let stem: String = std::path::Path::new(&self.entry_source)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("test")
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
                .take(80)
                .collect();
            let path = self
                .directory
                .join(format!("{stem}-{}.motrace", trace.trace.entry_fn));
            mo_host::trace_file::write_recording(&path, &bytes).map_err(|err| err.to_string())
        })();
        if let Err(message) = result {
            test_report_error(
                diags,
                "could not write test flight recording",
                observation.span,
                Some(&message),
            );
        }
    }
}

pub(crate) fn defect_outcome(defect: &Defect, outcome: TestOutcome) -> TraceOutcome {
    let reason = defect.reason.clone();
    let detail = defect.detail.clone();
    let frames = Vec::new();
    if outcome == TestOutcome::Failed {
        TraceOutcome::Failed {
            reason,
            detail,
            frames,
        }
    } else {
        TraceOutcome::Stopped {
            reason,
            detail,
            frames,
        }
    }
}
