use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use mo_bytecode::types::TypeTable;
use mo_bytecode::{Capability, TypeKind};
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_TRACE_BYTES, MO_LIMIT_TRACE_EVENTS, MO_LIMIT_TRACE_REDACTION_PATTERN_BYTES,
    MO_LIMIT_TRACE_REDACTION_PATTERNS,
};
use mo_heap::print::value_print_bounded;
use mo_heap::saved::{decode_value, encode_value};
use mo_heap::{Heap, Value};

use crate::HostError;

pub const TRACE_MAGIC: &[u8; 5] = b"MOTR\x02";
const TRACE_MAGIC_V1: &[u8; 5] = b"MOTR\x01";

#[must_use]
pub fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-csrf-token"
            | "x-xsrf-token"
    )
}

#[must_use]
pub fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    upper == "DATABASE_URL"
        || upper.contains("SECRET")
        || upper.contains("TOKEN")
        || upper.contains("KEY")
        || upper.contains("PASSWORD")
        || upper.contains("CREDENTIAL")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TraceKind {
    Main = 1,
    ApiRequest = 2,
    TestFailure = 4,
}

impl TraceKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Main),
            2 => Some(Self::ApiRequest),
            4 => Some(Self::TestFailure),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHttpRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceFrame {
    pub function: String,
    pub file: String,
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceOutcome {
    Returned(String),
    Failed {
        reason: String,
        detail: Option<String>,
        frames: Vec<TraceFrame>,
    },
    Stopped {
        reason: String,
        detail: Option<String>,
        frames: Vec<TraceFrame>,
    },
    HttpResponse {
        status: u16,
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceEventResult {
    Saved(Vec<u8>),
    Capability {
        cap_kind: u8,
        handle_id: u64,
    },
    OkCapability {
        cap_kind: u8,
        handle_id: u64,
        ok_tag: u32,
    },
    HostBug {
        reason: String,
        detail: Option<String>,
    },
}

pub const TRACE_WAKE_STEP: u8 = 1;
pub const TRACE_WAKE_TIMER: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceBoundaryEvent {
    HostOp {
        seq: u64,
        op: u32,
        op_name: String,
        cap_id: u64,
        args_saved: Vec<Vec<u8>>,
        args_display: Vec<String>,
        result: TraceEventResult,
        result_display: String,
    },
    ProcessWake {
        seq: u64,
        kind: u8,
        target: u64,
    },
    ActorCall {
        seq: u64,
        descriptor: u32,
        tool: u32,
        tool_name: String,
        args_saved: Vec<Vec<u8>>,
        args_display: Vec<String>,
        status: u8,
        reply_saved: Option<Vec<u8>>,
        reply_display: String,
    },
}

impl TraceBoundaryEvent {
    pub fn seq(&self) -> u64 {
        match self {
            Self::HostOp { seq, .. }
            | Self::ActorCall { seq, .. }
            | Self::ProcessWake { seq, .. } => *seq,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceFile {
    pub kind: TraceKind,
    pub entry_source: String,
    pub program_sha256: [u8; 32],
    pub entry_fn: u32,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub http_request: Option<RecordedHttpRequest>,
    pub events: Vec<TraceBoundaryEvent>,
    pub outcome: TraceOutcome,
    pub total_steps: u64,
    pub source_bundle: Vec<u8>,
    pub initial_args: Vec<Vec<u8>>,
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), String> {
    let len = u32::try_from(bytes.len()).map_err(|_| "trace value too large".to_string())?;
    put_u32(out, len);
    out.extend_from_slice(bytes);
    Ok(())
}

fn put_str(out: &mut Vec<u8>, s: &str) -> Result<(), String> {
    put_bytes(out, s.as_bytes())
}

fn put_opt_str(out: &mut Vec<u8>, s: &Option<String>) -> Result<(), String> {
    match s {
        Some(v) => {
            out.push(1);
            put_str(out, v)?;
        }
        None => out.push(0),
    }
    Ok(())
}

fn put_frames(out: &mut Vec<u8>, frames: &[TraceFrame]) -> Result<(), String> {
    put_u32(out, frames.len() as u32);
    for f in frames {
        put_str(out, &f.function)?;
        put_str(out, &f.file)?;
        put_u32(out, f.start);
        put_u32(out, f.end);
    }
    Ok(())
}

fn put_event_result(out: &mut Vec<u8>, result: &TraceEventResult) -> Result<(), String> {
    match result {
        TraceEventResult::Saved(bytes) => {
            out.push(1);
            put_bytes(out, bytes)?;
        }
        TraceEventResult::Capability {
            cap_kind,
            handle_id,
        } => {
            out.push(2);
            out.push(*cap_kind);
            put_u64(out, *handle_id);
        }
        TraceEventResult::OkCapability {
            cap_kind,
            handle_id,
            ok_tag,
        } => {
            out.push(3);
            out.push(*cap_kind);
            put_u64(out, *handle_id);
            put_u32(out, *ok_tag);
        }
        TraceEventResult::HostBug { reason, detail } => {
            out.push(4);
            put_str(out, reason)?;
            put_opt_str(out, detail)?;
        }
    }
    Ok(())
}

pub fn encode_trace(trace: &TraceFile) -> Result<Vec<u8>, String> {
    if trace.events.len() > MO_LIMIT_TRACE_EVENTS as usize {
        return Err("trace exceeds MO_LIMIT_TRACE_EVENTS".to_string());
    }
    let mut out = Vec::new();
    out.extend_from_slice(TRACE_MAGIC);
    out.push(trace.kind as u8);
    put_str(&mut out, &trace.entry_source)?;
    out.extend_from_slice(&trace.program_sha256);
    put_u32(&mut out, trace.entry_fn);
    put_u32(&mut out, trace.args.len() as u32);
    for a in &trace.args {
        put_str(&mut out, a)?;
    }
    put_u32(&mut out, trace.env.len() as u32);
    for (k, v) in &trace.env {
        put_str(&mut out, k)?;
        put_str(&mut out, v)?;
    }
    match &trace.http_request {
        Some(req) => {
            out.push(1);
            put_str(&mut out, &req.method)?;
            put_str(&mut out, &req.target)?;
            put_u32(&mut out, req.headers.len() as u32);
            for (k, v) in &req.headers {
                put_str(&mut out, k)?;
                put_str(&mut out, v)?;
            }
            put_bytes(&mut out, &req.body)?;
        }
        None => out.push(0),
    }
    put_u64(&mut out, trace.total_steps);
    match &trace.outcome {
        TraceOutcome::Returned(rendered) => {
            out.push(1);
            put_str(&mut out, rendered)?;
        }
        TraceOutcome::Failed {
            reason,
            detail,
            frames,
        } => {
            out.push(2);
            put_str(&mut out, reason)?;
            put_opt_str(&mut out, detail)?;
            put_frames(&mut out, frames)?;
        }
        TraceOutcome::Stopped {
            reason,
            detail,
            frames,
        } => {
            out.push(3);
            put_str(&mut out, reason)?;
            put_opt_str(&mut out, detail)?;
            put_frames(&mut out, frames)?;
        }
        TraceOutcome::HttpResponse { status, reason } => {
            out.push(4);
            put_u16(&mut out, *status);
            put_opt_str(&mut out, reason)?;
        }
    }
    put_u32(&mut out, trace.events.len() as u32);
    for event in &trace.events {
        match event {
            TraceBoundaryEvent::HostOp {
                seq,
                op,
                op_name,
                cap_id,
                args_saved,
                args_display,
                result,
                result_display,
            } => {
                out.push(1);
                put_u64(&mut out, *seq);
                put_u32(&mut out, *op);
                put_str(&mut out, op_name)?;
                put_u64(&mut out, *cap_id);
                put_u32(&mut out, args_saved.len() as u32);
                for a in args_saved {
                    put_bytes(&mut out, a)?;
                }
                for d in args_display {
                    put_str(&mut out, d)?;
                }
                put_event_result(&mut out, result)?;
                put_str(&mut out, result_display)?;
            }
            TraceBoundaryEvent::ProcessWake { seq, kind, target } => {
                out.push(3);
                put_u64(&mut out, *seq);
                out.push(*kind);
                put_u64(&mut out, *target);
            }
            TraceBoundaryEvent::ActorCall {
                seq,
                descriptor,
                tool,
                tool_name,
                args_saved,
                args_display,
                status,
                reply_saved,
                reply_display,
            } => {
                out.push(2);
                put_u64(&mut out, *seq);
                put_u32(&mut out, *descriptor);
                put_u32(&mut out, *tool);
                put_str(&mut out, tool_name)?;
                put_u32(&mut out, args_saved.len() as u32);
                for a in args_saved {
                    put_bytes(&mut out, a)?;
                }
                for d in args_display {
                    put_str(&mut out, d)?;
                }
                out.push(*status);
                match reply_saved {
                    Some(bytes) => {
                        out.push(1);
                        put_bytes(&mut out, bytes)?;
                    }
                    None => out.push(0),
                }
                put_str(&mut out, reply_display)?;
            }
        }
    }
    put_bytes(&mut out, &trace.source_bundle)?;
    put_u32(
        &mut out,
        u32::try_from(trace.initial_args.len())
            .map_err(|_| "too many initial trace arguments".to_string())?,
    );
    for arg in &trace.initial_args {
        put_bytes(&mut out, arg)?;
    }
    if out.len() as u64 > MO_LIMIT_TRACE_BYTES {
        return Err("trace exceeds MO_LIMIT_TRACE_BYTES".to_string());
    }
    Ok(out)
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.bytes.len() - self.pos < n {
            return Err("trace file is truncated".to_string());
        }
        let s = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn len_bytes(&mut self) -> Result<&'a [u8], String> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    fn string(&mut self) -> Result<String, String> {
        let b = self.len_bytes()?;
        String::from_utf8(b.to_vec()).map_err(|_| "trace holds invalid UTF-8".to_string())
    }

    fn opt_string(&mut self) -> Result<Option<String>, String> {
        match self.u8()? {
            1 => Ok(Some(self.string()?)),
            0 => Ok(None),
            _ => Err("trace file is corrupt".to_string()),
        }
    }

    fn count(&mut self, max: u64) -> Result<u32, String> {
        let n = self.u32()?;
        if u64::from(n) > max {
            return Err("trace count exceeds its limit".to_string());
        }
        Ok(n)
    }

    fn frames(&mut self) -> Result<Vec<TraceFrame>, String> {
        let n = self.count(4096)?;
        let mut frames = Vec::with_capacity(n as usize);
        for _ in 0..n {
            frames.push(TraceFrame {
                function: self.string()?,
                file: self.string()?,
                start: self.u32()?,
                end: self.u32()?,
            });
        }
        Ok(frames)
    }

    fn event_result(&mut self) -> Result<TraceEventResult, String> {
        match self.u8()? {
            1 => Ok(TraceEventResult::Saved(self.len_bytes()?.to_vec())),
            2 => {
                let cap_kind = self.u8()?;
                let handle_id = self.u64()?;
                Ok(TraceEventResult::Capability {
                    cap_kind,
                    handle_id,
                })
            }
            3 => {
                let cap_kind = self.u8()?;
                let handle_id = self.u64()?;
                let ok_tag = self.u32()?;
                Ok(TraceEventResult::OkCapability {
                    cap_kind,
                    handle_id,
                    ok_tag,
                })
            }
            4 => {
                let reason = self.string()?;
                let detail = self.opt_string()?;
                Ok(TraceEventResult::HostBug { reason, detail })
            }
            _ => Err("trace file is corrupt".to_string()),
        }
    }
}

pub fn decode_trace(bytes: &[u8]) -> Result<TraceFile, String> {
    if bytes.len() as u64 > MO_LIMIT_TRACE_BYTES {
        return Err("trace exceeds MO_LIMIT_TRACE_BYTES".to_string());
    }
    let legacy = bytes.starts_with(TRACE_MAGIC_V1);
    if !legacy && !bytes.starts_with(TRACE_MAGIC) {
        return Err("not a .motrace file".to_string());
    }
    let mut r = Reader {
        bytes,
        pos: TRACE_MAGIC.len(),
    };
    let kind = TraceKind::from_u8(r.u8()?).ok_or_else(|| "unknown trace kind".to_string())?;
    let entry_source = r.string()?;
    let mut program_sha256 = [0u8; 32];
    program_sha256.copy_from_slice(r.take(32)?);
    let entry_fn = r.u32()?;
    let argc = r.count(4096)?;
    let mut args = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        args.push(r.string()?);
    }
    let envc = r.count(65536)?;
    let mut env = Vec::with_capacity(envc as usize);
    for _ in 0..envc {
        env.push((r.string()?, r.string()?));
    }
    let http_request = match r.u8()? {
        1 => {
            let method = r.string()?;
            let target = r.string()?;
            let nh = r.count(4096)?;
            let mut headers = Vec::with_capacity(nh as usize);
            for _ in 0..nh {
                headers.push((r.string()?, r.string()?));
            }
            let body = r.len_bytes()?.to_vec();
            Some(RecordedHttpRequest {
                method,
                target,
                headers,
                body,
            })
        }
        0 => None,
        _ => return Err("trace file is corrupt".to_string()),
    };
    let total_steps = r.u64()?;
    let outcome = match r.u8()? {
        1 => TraceOutcome::Returned(r.string()?),
        2 => {
            let reason = r.string()?;
            let detail = r.opt_string()?;
            let frames = r.frames()?;
            TraceOutcome::Failed {
                reason,
                detail,
                frames,
            }
        }
        3 => {
            let reason = r.string()?;
            let detail = r.opt_string()?;
            let frames = r.frames()?;
            TraceOutcome::Stopped {
                reason,
                detail,
                frames,
            }
        }
        4 => {
            let status = r.u16()?;
            let reason = r.opt_string()?;
            TraceOutcome::HttpResponse { status, reason }
        }
        _ => return Err("trace file is corrupt".to_string()),
    };
    let nevents = r.count(MO_LIMIT_TRACE_EVENTS)?;
    let mut events = Vec::with_capacity(nevents.min(1 << 20) as usize);
    for _ in 0..nevents {
        match r.u8()? {
            3 => {
                let seq = r.u64()?;
                let kind = r.u8()?;
                let target = r.u64()?;
                events.push(TraceBoundaryEvent::ProcessWake { seq, kind, target });
            }
            1 => {
                let seq = r.u64()?;
                let op = r.u32()?;
                let op_name = r.string()?;
                let cap_id = r.u64()?;
                let nargs = r.count(64)?;
                let mut args_saved = Vec::with_capacity(nargs as usize);
                for _ in 0..nargs {
                    args_saved.push(r.len_bytes()?.to_vec());
                }
                let mut args_display = Vec::with_capacity(nargs as usize);
                for _ in 0..nargs {
                    args_display.push(r.string()?);
                }
                let result = r.event_result()?;
                let result_display = r.string()?;
                events.push(TraceBoundaryEvent::HostOp {
                    seq,
                    op,
                    op_name,
                    cap_id,
                    args_saved,
                    args_display,
                    result,
                    result_display,
                });
            }
            2 => {
                let seq = r.u64()?;
                let descriptor = r.u32()?;
                let tool = r.u32()?;
                let tool_name = r.string()?;
                let nargs = r.count(64)?;
                let mut args_saved = Vec::with_capacity(nargs as usize);
                for _ in 0..nargs {
                    args_saved.push(r.len_bytes()?.to_vec());
                }
                let mut args_display = Vec::with_capacity(nargs as usize);
                for _ in 0..nargs {
                    args_display.push(r.string()?);
                }
                let status = r.u8()?;
                let reply_saved = match r.u8()? {
                    1 => Some(r.len_bytes()?.to_vec()),
                    0 => None,
                    _ => return Err("trace file is corrupt".to_string()),
                };
                let reply_display = r.string()?;
                events.push(TraceBoundaryEvent::ActorCall {
                    seq,
                    descriptor,
                    tool,
                    tool_name,
                    args_saved,
                    args_display,
                    status,
                    reply_saved,
                    reply_display,
                });
            }
            _ => return Err("trace file is corrupt".to_string()),
        }
    }
    let (source_bundle, initial_args) = if legacy {
        (Vec::new(), Vec::new())
    } else {
        let source_bundle = r.len_bytes()?.to_vec();
        let count = r.count(mo_def::limits::MO_LIMIT_BYTECODE_PARAMETERS)?;
        let mut arguments = Vec::with_capacity(count as usize);
        for _ in 0..count {
            arguments.push(r.len_bytes()?.to_vec());
        }
        (source_bundle, arguments)
    };
    if r.pos != bytes.len() {
        return Err("trace file has trailing bytes".to_string());
    }
    Ok(TraceFile {
        kind,
        entry_source,
        program_sha256,
        entry_fn,
        args,
        env,
        http_request,
        events,
        outcome,
        total_steps,
        source_bundle,
        initial_args,
    })
}

#[must_use]
pub fn is_trace_file(path: &Path) -> bool {
    if path.extension().is_some_and(|ext| ext == "motrace") {
        return true;
    }
    #[cfg(unix)]
    let file = {
        let Ok(fd) = rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOCTTY
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        ) else {
            return false;
        };
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let mut magic = [0u8; 5];
    let mut reader = file;
    reader.read_exact(&mut magic).is_ok() && (&magic == TRACE_MAGIC || &magic == TRACE_MAGIC_V1)
}

fn cap_handle_id(cap: &mo_heap::CapabilityObj) -> usize {
    Rc::as_ptr(&cap.inner) as *const () as usize
}

fn display_value(types: &TypeTable, ty: u32, value: &Value) -> String {
    value_print_bounded(types, ty, value, true, 1024).unwrap_or_else(|| "<unprintable>".to_string())
}

fn redacted_env_map(types: &TypeTable, ty: u32, value: &Value) -> Option<Value> {
    const REDACTED: &str = "<REDACTED>";
    let ty = types.get(ty);
    let heap = Heap::new(MO_LIMIT_TRACE_BYTES as usize);
    let hidden = heap.alloc_text(REDACTED.to_owned()).ok()?;
    let mut map = mo_heap::table::MoMap::new(ty.parameters[0], ty.parameters[1]);
    for (key, value) in value.as_map().iter() {
        let value = if is_sensitive_env_name(key.as_text()) {
            &hidden
        } else {
            value
        };
        map.set(types, &heap, key.clone(), value.clone()).ok()?;
    }
    heap.alloc_map(map).ok()
}

fn collect_sensitive_env_values(value: &Value, out: &mut Vec<String>) {
    for (key, val) in value.as_map().iter() {
        if is_sensitive_env_name(key.as_text()) {
            let text = val.as_text();
            if !text.is_empty() && text != REDACTED && !out.iter().any(|s| s == text) {
                out.push(text.to_owned());
            }
        }
    }
}

struct TraceRecorderInner {
    kind: TraceKind,
    entry_source: String,
    program_sha256: [u8; 32],
    entry_fn: u32,
    args: Vec<String>,
    env: Vec<(String, String)>,
    http_request: Option<RecordedHttpRequest>,
    events: Vec<TraceBoundaryEvent>,
    next_seq: u64,
    cap_ids: HashMap<usize, u64>,
    next_cap_id: u64,
    overflowed: bool,
    recorded_secrets: Vec<String>,
}

#[derive(Clone)]
pub struct TraceRecorder {
    inner: Arc<Mutex<TraceRecorderInner>>,
}

impl TraceRecorder {
    #[must_use]
    pub fn new(
        kind: TraceKind,
        entry_source: String,
        program_sha256: [u8; 32],
        entry_fn: u32,
        args: Vec<String>,
        env: Vec<(String, String)>,
        http_request: Option<RecordedHttpRequest>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TraceRecorderInner {
                kind,
                entry_source,
                program_sha256,
                entry_fn,
                args,
                env,
                http_request,
                events: Vec::new(),
                next_seq: 0,
                cap_ids: HashMap::new(),
                next_cap_id: 1,
                overflowed: false,
                recorded_secrets: Vec::new(),
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TraceRecorderInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn logical_cap_id(&self, key: usize) -> u64 {
        let mut inner = self.lock();
        if let Some(&id) = inner.cap_ids.get(&key) {
            return id;
        }
        let id = inner.next_cap_id;
        inner.next_cap_id += 1;
        inner.cap_ids.insert(key, id);
        id
    }

    #[must_use]
    pub fn cap_id_of(&self, value: &Value) -> u64 {
        if let Value::Ref(r) = value
            && let mo_heap::HeapObj::Capability(cap) = r.obj()
        {
            return self.logical_cap_id(cap_handle_id(cap));
        }
        0
    }

    fn encode_args(
        &self,
        types: &TypeTable,
        arg_types: &[u32],
        args: &[Value],
    ) -> (Vec<Vec<u8>>, Vec<String>, u64) {
        let mut saved = Vec::with_capacity(args.len());
        let mut display = Vec::with_capacity(args.len());
        let mut cap_id = 0u64;
        for (i, arg) in args.iter().enumerate() {
            let ty = arg_types.get(i).copied().unwrap_or(0);
            let is_cap = types
                .items
                .get(ty as usize)
                .is_some_and(|t| t.kind == TypeKind::Capability);
            if is_cap {
                let id = self.cap_id_of(arg);
                if i == 0 {
                    cap_id = id;
                }
                saved.push(Vec::new());
                let name = types
                    .items
                    .get(ty as usize)
                    .and_then(|t| t.capability)
                    .map_or("capability", Capability::name);
                display.push(format!("<{name}#{id}>"));
            } else {
                let mut buf = Vec::new();
                if encode_value(types, ty, arg, &mut buf).is_err() {
                    buf = Vec::new();
                }
                display.push(display_value(types, ty, arg));
                saved.push(buf);
            }
        }
        (saved, display, cap_id)
    }

    fn display_value_for_result(
        types: &TypeTable,
        result_ty: u32,
        res: &Result<Value, HostError>,
    ) -> String {
        match res {
            Ok(v) => display_value(types, result_ty, v),
            Err(HostError::Bug { reason, .. }) => format!("bug: {reason}"),
            Err(_) => "host error".to_string(),
        }
    }

    pub fn record_host_op(
        &self,
        types: &TypeTable,
        op: HostOpId,
        result_ty: u32,
        arg_types: &[u32],
        args: &[Value],
        res: &Result<Value, HostError>,
    ) {
        let (mut args_saved, mut args_display, cap_id) = self.encode_args(types, arg_types, args);
        let env_argument = match op {
            HostOpId::EnvOf => Some(0),
            HostOpId::CommandWithEnv => Some(1),
            _ => None,
        };
        let mut newly_observed_secrets = Vec::new();
        if let Some(index) = env_argument
            && let Some(&arg_ty) = arg_types.get(index)
        {
            collect_sensitive_env_values(&args[index], &mut newly_observed_secrets);
            let mut bytes = Vec::new();
            let display = redacted_env_map(types, arg_ty, &args[index])
                .filter(|map| encode_value(types, arg_ty, map, &mut bytes).is_ok())
                .map_or_else(
                    || "<REDACTED>".to_string(),
                    |map| display_value(types, arg_ty, &map),
                );
            args_saved[index] = bytes;
            args_display[index] = display;
        }
        let safe_result = if op == HostOpId::EnvToMap {
            res.as_ref().ok().and_then(|value| {
                collect_sensitive_env_values(value, &mut newly_observed_secrets);
                redacted_env_map(types, result_ty, value)
            })
        } else {
            None
        };
        let result = match res {
            Ok(v) => {
                let ty_kind = types
                    .items
                    .get(result_ty as usize)
                    .map_or(TypeKind::Unit, |t| t.kind);
                if ty_kind == TypeKind::Capability {
                    let id = self.cap_id_of(v);
                    let kind = types.items[result_ty as usize]
                        .capability
                        .map_or(0, |c| c as u8);
                    TraceEventResult::Capability {
                        cap_kind: kind,
                        handle_id: id,
                    }
                } else if ty_kind == TypeKind::Choice
                    && let Some((ok_tag, payload_ty)) =
                        choice_capability_payload(types, result_ty, v)
                {
                    let inner_id = if let Value::ChoiceRef { payload, .. } = v
                        && let mo_heap::HeapObj::Capability(cap) = payload.obj()
                    {
                        self.logical_cap_id(cap_handle_id(cap))
                    } else {
                        0
                    };
                    let kind = types.items[payload_ty as usize]
                        .capability
                        .map_or(0, |c| c as u8);
                    TraceEventResult::OkCapability {
                        cap_kind: kind,
                        handle_id: inner_id,
                        ok_tag,
                    }
                } else {
                    let mut buf = Vec::new();
                    let saved = if op == HostOpId::EnvToMap {
                        safe_result.as_ref()
                    } else {
                        Some(v)
                    };
                    let ok = saved.is_some_and(|value| {
                        if encode_value(types, result_ty, value, &mut buf).is_ok() {
                            return true;
                        }
                        buf.clear();
                        if let Some((err_tag, err_ty)) =
                            cap_result_err_payload_ty(types, result_ty, value)
                        {
                            let scratch = Heap::new(4096);
                            let err_val =
                                scratch.extract_case_field(types, result_ty, value, err_tag, 0);
                            return encode_value(types, err_ty, &err_val, &mut buf).is_ok();
                        }
                        false
                    });
                    if !ok {
                        buf = Vec::new();
                    }
                    TraceEventResult::Saved(buf)
                }
            }
            Err(HostError::Bug { reason, detail }) => TraceEventResult::HostBug {
                reason: (*reason).to_string(),
                detail: detail.clone(),
            },
            Err(_) => TraceEventResult::Saved(Vec::new()),
        };
        let result_display = if op == HostOpId::EnvToMap {
            safe_result.as_ref().map_or_else(
                || "<REDACTED>".to_string(),
                |map| display_value(types, result_ty, map),
            )
        } else {
            Self::display_value_for_result(types, result_ty, res)
        };
        let mut inner = self.lock();
        for secret in newly_observed_secrets {
            if !inner.recorded_secrets.iter().any(|s| s == &secret) {
                inner.recorded_secrets.push(secret);
            }
        }
        if inner.events.len() >= MO_LIMIT_TRACE_EVENTS as usize {
            inner.overflowed = true;
            return;
        }
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.events.push(TraceBoundaryEvent::HostOp {
            seq,
            op: op as u32,
            op_name: op.info().name.to_string(),
            cap_id,
            args_saved,
            args_display,
            result,
            result_display,
        });
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recording needs every hostop argument plus result metadata"
    )]
    pub fn record_actor_call(
        &self,
        types: &TypeTable,
        descriptor: u32,
        tool: u32,
        tool_name: String,
        arg_types: &[u32],
        args: &[Value],
        status: u8,
        reply_ty: u32,
        reply: Option<&Value>,
    ) {
        let (args_saved, args_display, _) = self.encode_args(types, arg_types, args);
        let (reply_saved, reply_display) = match reply {
            Some(v) => {
                let mut buf = Vec::new();
                if encode_value(types, reply_ty, v, &mut buf).is_err() {
                    buf = Vec::new();
                }
                (Some(buf), display_value(types, reply_ty, v))
            }
            None => (None, String::new()),
        };
        let mut inner = self.lock();
        if inner.events.len() >= MO_LIMIT_TRACE_EVENTS as usize {
            inner.overflowed = true;
            return;
        }
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner.events.push(TraceBoundaryEvent::ActorCall {
            seq,
            descriptor,
            tool,
            tool_name,
            args_saved,
            args_display,
            status,
            reply_saved,
            reply_display,
        });
    }

    pub fn record_process_wake(&self, kind: u8, target: u64) {
        let mut inner = self.lock();
        if inner.events.len() >= MO_LIMIT_TRACE_EVENTS as usize {
            inner.overflowed = true;
            return;
        }
        let seq = inner.next_seq;
        inner.next_seq += 1;
        inner
            .events
            .push(TraceBoundaryEvent::ProcessWake { seq, kind, target });
    }

    #[must_use]
    pub fn finish(&self, outcome: TraceOutcome, total_steps: u64) -> TraceFile {
        let inner = self.lock();
        let mut trace = TraceFile {
            kind: inner.kind,
            entry_source: inner.entry_source.clone(),
            program_sha256: inner.program_sha256,
            entry_fn: inner.entry_fn,
            args: inner.args.clone(),
            env: inner.env.clone(),
            http_request: inner.http_request.clone(),
            events: inner.events.clone(),
            outcome,
            total_steps,
            source_bundle: Vec::new(),
            initial_args: Vec::new(),
        };
        if !inner.recorded_secrets.is_empty() {
            let mut secrets = Secrets::default();
            for s in &inner.recorded_secrets {
                let _ = secrets.add(s);
            }
            if !secrets.0.is_empty() {
                scrub_recorded_trace(&mut trace, &secrets);
            }
        }
        trace
    }
}

fn cap_result_err_ty(types: &TypeTable, result_ty: u32) -> Option<(u32, u32)> {
    let ty = types.items.get(result_ty as usize)?;
    if ty.kind != TypeKind::Choice || ty.cases.len() != 2 {
        return None;
    }
    let ok_case = &ty.cases[0];
    let err_case = &ty.cases[1];
    if ok_case.fields.len() != 1 || err_case.fields.len() != 1 {
        return None;
    }
    let ok_ty = ok_case.fields[0].ty;
    let err_ty = err_case.fields[0].ty;
    (types.items.get(ok_ty as usize)?.kind == TypeKind::Capability).then_some((1, err_ty))
}

fn cap_result_err_payload_ty(types: &TypeTable, result_ty: u32, v: &Value) -> Option<(u32, u32)> {
    if !matches!(v, Value::ChoiceRef { .. } | Value::ChoiceInline { .. }) {
        return None;
    }
    let (err_tag, err_ty) = cap_result_err_ty(types, result_ty)?;
    (v.as_tag() == err_tag).then_some((err_tag, err_ty))
}

fn choice_capability_payload(types: &TypeTable, result_ty: u32, v: &Value) -> Option<(u32, u32)> {
    if !matches!(v, Value::ChoiceRef { .. } | Value::ChoiceInline { .. }) {
        return None;
    }
    let tag = v.as_tag();
    let ty = types.items.get(result_ty as usize)?;
    let case = ty.cases.get(tag as usize)?;
    if case.fields.len() != 1 {
        return None;
    }
    let payload_ty = case.fields[0].ty;
    let payload_kind = types.items.get(payload_ty as usize)?.kind;
    if payload_kind == TypeKind::Capability {
        Some((tag, payload_ty))
    } else {
        None
    }
}

pub struct ReplayHandleCap {
    pub id: u64,
}

#[derive(Clone)]
pub enum TraceMode {
    Record(TraceRecorder),
    Replay(TracePlayer),
}

struct TracePlayerInner {
    events: Arc<[TraceBoundaryEvent]>,
    cursor: usize,
}

#[derive(Clone)]
pub struct TracePlayer {
    inner: Arc<Mutex<TracePlayerInner>>,
}

impl TracePlayer {
    #[must_use]
    pub fn new(events: Vec<TraceBoundaryEvent>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TracePlayerInner {
                events: events.into(),
                cursor: 0,
            })),
        }
    }

    #[must_use]
    pub fn fork_at(&self, cursor: usize) -> Option<Self> {
        let events = Arc::clone(&self.lock().events);
        if cursor > events.len() {
            return None;
        }
        Some(Self {
            inner: Arc::new(Mutex::new(TracePlayerInner { events, cursor })),
        })
    }

    pub fn seek(&self, cursor: usize) -> bool {
        let mut inner = self.lock();
        if cursor > inner.events.len() {
            return false;
        }
        inner.cursor = cursor;
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TracePlayerInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn events_consumed(&self) -> usize {
        self.lock().cursor
    }

    #[must_use]
    pub fn events_total(&self) -> usize {
        self.lock().events.len()
    }

    #[must_use]
    pub fn has_process_wakes(&self) -> bool {
        self.lock()
            .events
            .iter()
            .any(|ev| matches!(ev, TraceBoundaryEvent::ProcessWake { .. }))
    }

    #[must_use]
    pub fn try_consume_process_wake(&self, expected_kind: u8) -> Option<u64> {
        let mut inner = self.lock();
        let TraceBoundaryEvent::ProcessWake { kind, target, .. } =
            inner.events.get(inner.cursor)?
        else {
            return None;
        };
        if *kind != expected_kind {
            return None;
        }
        let target = *target;
        inner.cursor += 1;
        Some(target)
    }

    pub fn consume_process_wake(&self, expected_kind: u8) -> Result<u64, HostError> {
        let mut inner = self.lock();
        let Some(event) = inner.events.get(inner.cursor) else {
            return Err(Self::diverged(
                "recorded trace ended before scheduler step".to_string(),
            ));
        };
        let TraceBoundaryEvent::ProcessWake { kind, target, .. } = event else {
            return Err(Self::diverged(
                "expected recorded scheduler step, saw another boundary event".to_string(),
            ));
        };
        if *kind != expected_kind {
            return Err(Self::diverged(format!(
                "recorded scheduler wake kind {kind}, expected {expected_kind}"
            )));
        }
        let target = *target;
        inner.cursor += 1;
        Ok(target)
    }

    fn diverged(what: String) -> HostError {
        HostError::Bug {
            reason: "trace replay diverged from recorded host operation",
            detail: Some(what),
        }
    }

    fn alloc_replay_cap(
        heap: &Heap,
        cap_kind: u8,
        ty: u32,
        handle_id: u64,
    ) -> Result<Value, HostError> {
        let Some(cap) = Capability::from_u32(u32::from(cap_kind)) else {
            return Err(HostError::Bug {
                reason: "trace replay diverged from recorded host operation",
                detail: Some(format!("unknown capability kind {cap_kind}")),
            });
        };
        Ok(heap.alloc_capability(cap, ty, Rc::new(ReplayHandleCap { id: handle_id }))?)
    }

    pub fn replay_host_call(
        &self,
        heap: &Heap,
        types: &TypeTable,
        op: HostOpId,
        result_ty: u32,
    ) -> Result<Value, HostError> {
        let event = {
            let mut inner = self.lock();
            let Some(event) = inner.events.get(inner.cursor) else {
                return Err(Self::diverged(format!(
                    "recorded trace ended before {} (op {})",
                    op.info().name,
                    op as u32
                )));
            };
            let TraceBoundaryEvent::HostOp {
                op: recorded_op,
                result,
                ..
            } = event
            else {
                return Err(Self::diverged(format!(
                    "expected recorded actor call, program called {}",
                    op.info().name
                )));
            };
            if *recorded_op != op as u32 {
                let recorded_name =
                    HostOpId::from_u32(*recorded_op).map_or("unknown", |o| o.info().name);
                return Err(Self::diverged(format!(
                    "recorded {recorded_name} (op {recorded_op}), program called {} (op {})",
                    op.info().name,
                    op as u32
                )));
            }
            let result = result.clone();
            inner.cursor += 1;
            result
        };
        match event {
            TraceEventResult::Saved(bytes) => {
                if bytes.is_empty() {
                    if types.get(result_ty).kind == TypeKind::Unit {
                        return Ok(Value::Unit);
                    }
                    return Err(Self::diverged(format!(
                        "recorded result for {} is missing",
                        op.info().name
                    )));
                }
                if let Ok(val) = decode_value(heap, types, result_ty, &bytes) {
                    return Ok(val);
                }
                if let Some((err_tag, err_ty)) = cap_result_err_ty(types, result_ty)
                    && let Ok(err_val) = decode_value(heap, types, err_ty, &bytes)
                {
                    return Ok(heap.make_case(types, result_ty, err_tag, vec![err_val])?);
                }
                Err(Self::diverged(format!(
                    "recorded result for {} does not decode",
                    op.info().name
                )))
            }
            TraceEventResult::Capability {
                cap_kind,
                handle_id,
            } => Self::alloc_replay_cap(heap, cap_kind, result_ty, handle_id),
            TraceEventResult::OkCapability {
                cap_kind,
                handle_id,
                ok_tag,
            } => {
                let ty = types
                    .items
                    .get(result_ty as usize)
                    .ok_or_else(|| Self::diverged("unknown result type".to_string()))?;
                let case = ty
                    .cases
                    .get(ok_tag as usize)
                    .ok_or_else(|| Self::diverged(format!("unknown case tag {ok_tag}")))?;
                if case.fields.len() != 1 {
                    return Err(Self::diverged(format!(
                        "case tag {ok_tag} is not a single-payload capability case"
                    )));
                }
                let payload_ty = case.fields[0].ty;
                let inner_cap = Self::alloc_replay_cap(heap, cap_kind, payload_ty, handle_id)?;
                Ok(heap.make_case(types, result_ty, ok_tag, vec![inner_cap])?)
            }
            TraceEventResult::HostBug { reason, detail } => {
                let detail = match detail {
                    Some(d) => Some(format!("replayed host bug: {reason}: {d}")),
                    None => Some(format!("replayed host bug: {reason}")),
                };
                Err(HostError::Bug {
                    reason: "replayed host bug",
                    detail,
                })
            }
        }
    }

    pub fn replay_actor_call(
        &self,
        heap: &Heap,
        types: &TypeTable,
        descriptor: u32,
        tool: u32,
        reply_ty: u32,
    ) -> Result<Value, String> {
        let event = {
            let mut inner = self.lock();
            let Some(event) = inner.events.get(inner.cursor) else {
                return Err(
                    "trace replay diverged: recorded trace ended before actor call".to_string(),
                );
            };
            let TraceBoundaryEvent::ActorCall {
                descriptor: recorded_desc,
                tool: recorded_tool,
                status,
                reply_saved,
                ..
            } = event
            else {
                return Err(
                    "trace replay diverged: expected recorded host operation, program made an actor call"
                        .to_string(),
                );
            };
            if *recorded_desc != descriptor || *recorded_tool != tool {
                return Err(format!(
                    "trace replay diverged: recorded actor call {recorded_desc}/{recorded_tool}, program called {descriptor}/{tool}"
                ));
            }
            let pair = (*status, reply_saved.clone());
            inner.cursor += 1;
            pair
        };
        let (status, reply_saved) = (event.0, event.1);
        match reply_saved {
            Some(bytes) if !bytes.is_empty() => decode_value(heap, types, reply_ty, &bytes)
                .map_err(|_| {
                    "trace replay diverged: recorded actor reply does not decode".to_string()
                }),
            _ => {
                if status == 0 {
                    Ok(Value::Unit)
                } else {
                    Err(format!(
                        "trace replay diverged: recorded actor call failed with status {status}"
                    ))
                }
            }
        }
    }
}

const REDACTED: &str = "<REDACTED>";
const QUOTED_REDACTED: &str = "\"<REDACTED>\"";

fn saved_parts(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut r = Reader {
        bytes: bytes.strip_prefix(b"MOSV\x01")?,
        pos: 0,
    };
    let schema = r.len_bytes().ok()?;
    Some((schema, &r.bytes[r.pos..]))
}

fn leaf_bytes(payload: &[u8]) -> Option<&[u8]> {
    let mut r = Reader {
        bytes: payload,
        pos: 0,
    };
    let value = r.len_bytes().ok()?;
    (r.pos == payload.len()).then_some(value)
}

fn redact_leaf(saved: &mut Vec<u8>, payload_len: usize) -> Option<()> {
    saved.truncate(saved.len().checked_sub(payload_len)?);
    put_str(saved, REDACTED).ok()
}

#[derive(Default)]
struct Secrets(Vec<String>);

impl Secrets {
    fn add(&mut self, value: &str) -> Option<()> {
        if value.is_empty() || value == REDACTED || self.0.iter().any(|v| v == value) {
            return Some(());
        }
        if self.0.len() + 2 > MO_LIMIT_TRACE_REDACTION_PATTERNS as usize
            || value.len() > MO_LIMIT_TRACE_REDACTION_PATTERN_BYTES as usize
        {
            return None;
        }
        self.0.push(value.to_owned());
        let mut literal = String::new();
        mo_heap::print::quote_structural(&mut literal, value, Some('"'));
        let escaped = &literal[1..literal.len() - 1];
        if escaped != value {
            self.0.push(escaped.to_owned());
        }
        Some(())
    }

    fn header(&mut self, name: &str, value: &str) -> Option<()> {
        self.add(value)?;
        if name.eq_ignore_ascii_case("authorization")
            || name.eq_ignore_ascii_case("proxy-authorization")
        {
            if let Some((_, token)) = value.split_once(char::is_whitespace) {
                self.add(token.trim())?;
            }
        } else if name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("set-cookie") {
            for cookie in value.split(';') {
                if let Some((_, token)) = cookie.split_once('=') {
                    self.add(token.trim().trim_matches('"'))?;
                }
                if name.eq_ignore_ascii_case("set-cookie") {
                    break;
                }
            }
        }
        Some(())
    }

    fn matches(&self, s: &str) -> bool {
        self.0.iter().any(|p| s.len() >= p.len() && s.contains(p))
    }

    fn matches_bytes(&self, bytes: &[u8]) -> bool {
        !self.0.is_empty()
            && bytes
                .utf8_chunks()
                .any(|c| !c.valid().is_empty() && self.matches(c.valid()))
    }

    fn field(&self, s: &mut String) {
        if self.matches(s) {
            *s = REDACTED.to_owned();
        }
    }

    fn pair(&self, saved: &mut Vec<u8>, display: &mut String) -> Option<()> {
        if self.matches_bytes(saved) {
            let (schema, payload) = saved_parts(saved)?;
            if self.matches_bytes(schema)
                || !matches!(schema.first(), Some(10 | 11))
                || !self.matches_bytes(leaf_bytes(payload)?)
            {
                return None;
            }
            *display = if schema.first() == Some(&10) {
                QUOTED_REDACTED.to_owned()
            } else {
                format!(
                    "bytes[{}]",
                    REDACTED
                        .bytes()
                        .map(|b| b.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            redact_leaf(saved, payload.len())?;
        } else if self.matches(display) {
            return None;
        }
        Some(())
    }
}

pub struct RedactedTrace {
    pub trace: TraceFile,
    secrets: Secrets,
}

impl RedactedTrace {
    #[must_use]
    pub fn permits_text(&self, output: &str) -> bool {
        !self.secrets.matches(output)
    }
}

fn redact_saved_env_map(
    saved: &mut Vec<u8>,
    result_display: &mut String,
    secrets: &mut Secrets,
) -> Option<()> {
    let (schema, payload) = saved_parts(saved)?;
    if schema.first() != Some(&16) {
        return None;
    }
    let mut r = Reader {
        bytes: payload,
        pos: 0,
    };
    let count = r.count(mo_def::limits::MO_LIMIT_COLLECTION_SIZE).ok()?;
    let mut pairs = Vec::with_capacity(count as usize);
    let mut changed = false;
    for _ in 0..count {
        let key = std::str::from_utf8(r.len_bytes().ok()?).ok()?.to_owned();
        let val = std::str::from_utf8(r.len_bytes().ok()?).ok()?.to_owned();
        if is_sensitive_env_name(&key) {
            if !val.is_empty() && val != REDACTED {
                secrets.add(&val)?;
                changed = true;
            }
            pairs.push((key, REDACTED.to_owned()));
        } else {
            pairs.push((key, val));
        }
    }
    if r.pos != payload.len() {
        return None;
    }
    if changed {
        let prefix_len = saved.len().checked_sub(payload.len())?;
        saved.truncate(prefix_len);
        put_u32(saved, count);
        let mut display = String::from("{");
        for (idx, (k, v)) in pairs.iter().enumerate() {
            put_str(saved, k).ok()?;
            put_str(saved, v).ok()?;
            if idx > 0 {
                display.push_str(", ");
            }
            mo_heap::print::quote_structural(&mut display, k, Some('"'));
            display.push_str(": ");
            mo_heap::print::quote_structural(&mut display, v, Some('"'));
        }
        display.push('}');
        *result_display = display;
    }
    Some(())
}

fn scrub_recorded_pair(secrets: &Secrets, saved: &mut Vec<u8>, display: &mut String) {
    if secrets.pair(saved, display).is_none() {
        if secrets.matches_bytes(saved) {
            saved.clear();
        }
        secrets.field(display);
    }
}

fn scrub_recorded_trace(trace: &mut TraceFile, secrets: &Secrets) {
    for arg in &mut trace.args {
        secrets.field(arg);
    }
    if let Some(req) = &mut trace.http_request {
        secrets.field(&mut req.method);
        secrets.field(&mut req.target);
        for (k, v) in &mut req.headers {
            secrets.field(k);
            secrets.field(v);
        }
        if secrets.matches_bytes(&req.body) {
            req.body = REDACTED.as_bytes().to_vec();
        }
    }
    match &mut trace.outcome {
        TraceOutcome::Returned(s) => {
            if secrets.matches(s) {
                *s = if s.starts_with('"') && s.ends_with('"') {
                    QUOTED_REDACTED.to_owned()
                } else {
                    REDACTED.to_owned()
                };
            }
        }
        TraceOutcome::Failed {
            reason,
            detail,
            frames,
        }
        | TraceOutcome::Stopped {
            reason,
            detail,
            frames,
        } => {
            secrets.field(reason);
            if let Some(s) = detail {
                secrets.field(s);
            }
            for frame in frames {
                secrets.field(&mut frame.file);
                secrets.field(&mut frame.function);
            }
        }
        TraceOutcome::HttpResponse { reason, .. } => {
            if let Some(s) = reason {
                secrets.field(s);
            }
        }
    }
    for event in &mut trace.events {
        let (args, displays) = match event {
            TraceBoundaryEvent::HostOp {
                op_name,
                args_saved,
                args_display,
                result,
                result_display,
                ..
            } => {
                secrets.field(op_name);
                match result {
                    TraceEventResult::Saved(saved) => {
                        scrub_recorded_pair(secrets, saved, result_display);
                    }
                    TraceEventResult::HostBug { reason, detail } => {
                        secrets.field(reason);
                        if let Some(s) = detail {
                            secrets.field(s);
                        }
                        secrets.field(result_display);
                    }
                    _ => secrets.field(result_display),
                }
                (args_saved, args_display)
            }
            TraceBoundaryEvent::ActorCall {
                tool_name,
                args_saved,
                args_display,
                reply_saved,
                reply_display,
                ..
            } => {
                secrets.field(tool_name);
                if let Some(saved) = reply_saved {
                    scrub_recorded_pair(secrets, saved, reply_display);
                } else {
                    secrets.field(reply_display);
                }
                (args_saved, args_display)
            }
            TraceBoundaryEvent::ProcessWake { .. } => continue,
        };
        for (saved, display) in args.iter_mut().zip(displays) {
            scrub_recorded_pair(secrets, saved, display);
        }
    }
}

#[must_use]
pub fn redact_trace_for_export(mut trace: TraceFile) -> Option<RedactedTrace> {
    let mut secrets = Secrets::default();
    for (k, v) in trace.env.drain(..) {
        if is_sensitive_env_name(&k) {
            secrets.add(&v)?;
        }
    }
    if let Some(req) = &mut trace.http_request {
        for (k, v) in &mut req.headers {
            if is_sensitive_header_name(k) {
                secrets.header(k.trim(), v)?;
                *v = REDACTED.to_owned();
            }
        }
    }
    for event in &mut trace.events {
        let TraceBoundaryEvent::HostOp {
            op,
            args_saved,
            result,
            result_display,
            ..
        } = event
        else {
            continue;
        };
        if *op == HostOpId::EnvToMap as u32 {
            let TraceEventResult::Saved(saved) = result else {
                return None;
            };
            redact_saved_env_map(saved, result_display, &mut secrets)?;
            continue;
        }
        if *op != HostOpId::EnvGet as u32 {
            continue;
        }
        let (schema, key) = saved_parts(args_saved.get(1)?)?;
        if schema.first() != Some(&10) {
            return None;
        }
        if !is_sensitive_env_name(std::str::from_utf8(leaf_bytes(key)?).ok()?) {
            continue;
        }
        let TraceEventResult::Saved(saved) = result else {
            return None;
        };
        let (schema, payload) = saved_parts(saved)?;
        if schema.first() != Some(&18) {
            return None;
        }
        let tag = payload.get(..4)?;
        let fields = payload.get(4..8)?;
        let leaf = payload.get(8..)?;
        if tag == 0u32.to_le_bytes() && fields == tag && leaf.is_empty() {
            *result_display = "None".to_owned();
        } else if tag == 1u32.to_le_bytes() && fields == tag {
            secrets.add(std::str::from_utf8(leaf_bytes(leaf)?).ok()?)?;
            redact_leaf(saved, leaf.len())?;
            *result_display = format!("Some({QUOTED_REDACTED})");
        } else {
            return None;
        }
    }
    if secrets.0.is_empty() {
        return Some(RedactedTrace { trace, secrets });
    }
    if secrets.matches(&trace.entry_source) {
        return None;
    }
    for arg in &mut trace.args {
        secrets.field(arg);
    }
    if let Some(req) = &mut trace.http_request {
        secrets.field(&mut req.method);
        secrets.field(&mut req.target);
        for (k, v) in &mut req.headers {
            secrets.field(k);
            secrets.field(v);
        }
        if secrets.matches_bytes(&req.body) {
            req.body = REDACTED.as_bytes().to_vec();
        }
    }
    match &mut trace.outcome {
        TraceOutcome::Returned(s) => {
            if secrets.matches(s) {
                if !s.starts_with('"') || !s.ends_with('"') {
                    return None;
                }
                *s = QUOTED_REDACTED.to_owned();
            }
        }
        TraceOutcome::Failed {
            reason,
            detail,
            frames,
        }
        | TraceOutcome::Stopped {
            reason,
            detail,
            frames,
        } => {
            secrets.field(reason);
            if let Some(s) = detail {
                secrets.field(s);
            }
            for frame in frames {
                secrets.field(&mut frame.file);
                secrets.field(&mut frame.function);
            }
        }
        TraceOutcome::HttpResponse { reason, .. } => {
            if let Some(s) = reason {
                secrets.field(s);
            }
        }
    }
    for event in &mut trace.events {
        let (args, displays) = match event {
            TraceBoundaryEvent::HostOp {
                op_name,
                args_saved,
                args_display,
                result,
                result_display,
                ..
            } => {
                secrets.field(op_name);
                match result {
                    TraceEventResult::Saved(saved) => secrets.pair(saved, result_display)?,
                    TraceEventResult::HostBug { reason, detail } => {
                        secrets.field(reason);
                        if let Some(s) = detail {
                            secrets.field(s);
                        }
                        secrets.field(result_display);
                    }
                    _ => secrets.field(result_display),
                }
                (args_saved, args_display)
            }
            TraceBoundaryEvent::ActorCall {
                tool_name,
                args_saved,
                args_display,
                reply_saved,
                reply_display,
                ..
            } => {
                secrets.field(tool_name);
                if let Some(saved) = reply_saved {
                    secrets.pair(saved, reply_display)?;
                } else {
                    secrets.field(reply_display);
                }
                (args_saved, args_display)
            }
            TraceBoundaryEvent::ProcessWake { .. } => continue,
        };
        if args.len() != displays.len() {
            return None;
        }
        for (saved, display) in args.iter_mut().zip(displays) {
            secrets.pair(saved, display)?;
        }
    }
    if secrets.matches_bytes(&trace.source_bundle)
        || trace
            .initial_args
            .iter()
            .any(|arg| secrets.matches_bytes(arg))
    {
        return None;
    }
    Some(RedactedTrace { trace, secrets })
}

#[must_use]
pub fn redact_http_trace_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    let trace = redact_trace_for_export(decode_trace(raw).ok()?)?;
    let bytes = encode_trace(&trace.trace).ok()?;
    (!trace.secrets.matches_bytes(&bytes)).then_some(bytes)
}

#[cfg(test)]
mod env_to_map_redaction_tests {
    use super::*;
    use mo_bytecode::types::TypeTable;
    use mo_bytecode::{TypeDef, TypeKind};
    use mo_heap::table::MoMap;

    #[test]
    fn env_to_map_secrets_scrubbed_on_record_and_export() {
        let text_ty = 0u32;
        let map_ty = 1u32;
        let env_ty = 2u32;
        let items = vec![
            TypeDef {
                kind: TypeKind::Text,
                parameters: Vec::new(),
                result: 0,
                function: 0,
                capability: None,
                name_idx: None,
                name: None,
                fields: Vec::new(),
                cases: Vec::new(),
                is_reference: true,
                has_fields: false,
            },
            TypeDef {
                kind: TypeKind::Map,
                parameters: vec![text_ty, text_ty],
                result: 0,
                function: 0,
                capability: None,
                name_idx: None,
                name: None,
                fields: Vec::new(),
                cases: Vec::new(),
                is_reference: true,
                has_fields: false,
            },
            TypeDef {
                kind: TypeKind::Capability,
                parameters: Vec::new(),
                result: 0,
                function: 0,
                capability: Some(Capability::Env),
                name_idx: None,
                name: None,
                fields: Vec::new(),
                cases: Vec::new(),
                is_reference: true,
                has_fields: false,
            },
        ];
        let types = TypeTable::finish(items, Vec::new()).expect("finish type table");

        let heap = Heap::new(4 * 1024 * 1024);
        let mut map = MoMap::new(text_ty, text_ty);
        let k = heap.alloc_text("API_KEY".to_string()).expect("key");
        let v = heap
            .alloc_text("TOP_SECRET_ENV_MAP_VALUE".to_string())
            .expect("val");
        map.set(&types, &heap, k, v).expect("map set");
        let map_val = heap.alloc_map(map).expect("alloc map");
        let env_cap = heap
            .alloc_capability(Capability::Env, env_ty, Rc::new(()))
            .expect("env cap");

        let recorder = TraceRecorder::new(
            TraceKind::Main,
            "main.mo".to_string(),
            [0u8; 32],
            0,
            Vec::new(),
            Vec::new(),
            None,
        );
        recorder.record_host_op(
            &types,
            HostOpId::EnvToMap,
            map_ty,
            &[env_ty],
            &[env_cap],
            &Ok(map_val),
        );
        let file_arg = heap
            .alloc_text("file_TOP_SECRET_ENV_MAP_VALUE".to_string())
            .expect("file arg");
        let file_res = heap.alloc_text("hello".to_string()).expect("file res");
        recorder.record_host_op(
            &types,
            HostOpId::FilesReadText,
            text_ty,
            &[env_ty, text_ty],
            &[
                heap.alloc_capability(Capability::Files, env_ty, Rc::new(()))
                    .expect("files cap"),
                file_arg,
            ],
            &Ok(file_res),
        );

        let recorded = recorder.finish(TraceOutcome::Returned("0".to_string()), 10);
        let wire = encode_trace(&recorded).expect("encode trace");
        assert!(
            !wire
                .windows("TOP_SECRET_ENV_MAP_VALUE".len())
                .any(|w| w == b"TOP_SECRET_ENV_MAP_VALUE"),
            "Env.to_map secret leaked into .motrace"
        );
        let exported = redact_trace_for_export(recorded).expect("export redaction succeeds");
        let exported_wire = encode_trace(&exported.trace).expect("encode exported");
        assert!(
            !exported_wire
                .windows("TOP_SECRET_ENV_MAP_VALUE".len())
                .any(|w| w == b"TOP_SECRET_ENV_MAP_VALUE"),
            "Env.to_map secret leaked into exported trace"
        );
    }
}
