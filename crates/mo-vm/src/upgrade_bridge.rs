use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};

use mo_def::limits::{MO_LIMIT_UPGRADE_RESTART_HEAP, MO_LIMIT_UPGRADE_RESTART_WORK};

use crate::{ActorBackend, Engine, Image, Limits, SharedNativeCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainOutcome {
    Drained,
    Purged { count: usize },
}

pub(crate) enum UpgradeCommand {
    DrainOld {
        timeout_ms: u64,
        force_purge: bool,
        reply: SyncSender<Result<DrainOutcome, Vec<u64>>>,
    },
    Activate {
        code: UpgradeInput,
        main_fn: u32,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
        reply: SyncSender<Result<u64, String>>,
    },
}

pub struct PreparedUpgrade {
    file: mo_bytecode::VerifiedBytecode,
    #[cfg(feature = "jit")]
    native: crate::jit_runtime::NativeCode,
}

impl PreparedUpgrade {
    pub fn compile(wire: &[u8], engine: Engine) -> Result<Self, String> {
        if !engine.is_available() {
            return Err(crate::EngineError::Unavailable.to_string());
        }
        let file = load(wire)?;
        #[cfg(feature = "jit")]
        let native = if engine == Engine::Jit {
            let compiled =
                crate::jit_runtime::compile_lazy(&file).map_err(|error| error.to_string())?;
            Arc::new(std::sync::OnceLock::from(Ok(compiled)))
        } else {
            Default::default()
        };
        Ok(Self {
            file,
            #[cfg(feature = "jit")]
            native,
        })
    }

    #[must_use]
    pub fn shared_native_code(&self) -> SharedNativeCode {
        SharedNativeCode {
            program_checksum: self.file.program_checksum,
            header_checksum: self.file.header.checksum,
            function_count: self.file.functions.len(),
            #[cfg(feature = "jit")]
            native: Arc::clone(&self.native),
        }
    }
}

pub(crate) enum UpgradeInput {
    Wire(Vec<u8>),
    Prepared(Box<PreparedUpgrade>),
}

impl UpgradeInput {
    pub(crate) fn init(self, limits: Limits, engine: Engine) -> Result<Image, String> {
        let prepared = match self {
            Self::Wire(wire) => PreparedUpgrade::compile(&wire, engine)?,
            Self::Prepared(prepared) => *prepared,
        };
        let init_limits = Limits {
            heap_size: limits.heap_size.min(MO_LIMIT_UPGRADE_RESTART_HEAP as usize),
            ..limits
        };
        let mut image =
            Image::init_bounded(prepared.file, init_limits, MO_LIMIT_UPGRADE_RESTART_WORK)
                .map_err(|error| {
                    format!("failed to initialize upgrade image: {}", error.1.reason)
                })?;
        #[cfg(feature = "jit")]
        {
            image.native = prepared.native;
        }
        image
            .set_engine(engine)
            .map_err(|error| error.to_string())?;
        Ok(image)
    }
}

fn load(wire: &[u8]) -> Result<mo_bytecode::VerifiedBytecode, String> {
    mo_bytecode::load(wire).map_err(|error| format!("invalid upgrade bytecode: {error}"))
}

#[derive(Default)]
pub(crate) struct UpgradeWake {
    waker: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl UpgradeWake {
    pub(crate) fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        let mut g = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        *g = Some(Box::new(waker));
    }

    pub(crate) fn clear_waker(&self) {
        let mut g = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        *g = None;
    }

    pub(crate) fn notify(&self) {
        let g = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ref cb) = *g {
            cb();
        }
    }
}

#[derive(Clone)]
pub struct CodeUpgradeHandle {
    tx: Sender<UpgradeCommand>,
    wake: Arc<UpgradeWake>,
}

pub struct CodeUpgradeReceiver {
    pub(crate) rx: Receiver<UpgradeCommand>,
    pub(crate) wake: Arc<UpgradeWake>,
}

#[must_use]
pub fn code_upgrade_channel() -> (CodeUpgradeHandle, CodeUpgradeReceiver) {
    let (tx, rx) = mpsc::channel();
    let wake = Arc::new(UpgradeWake::default());
    (
        CodeUpgradeHandle {
            tx,
            wake: Arc::clone(&wake),
        },
        CodeUpgradeReceiver { rx, wake },
    )
}

pub struct PendingDrainHandle {
    rx: Receiver<Result<DrainOutcome, Vec<u64>>>,
}

impl PendingDrainHandle {
    pub fn try_poll(&self) -> Option<Result<DrainOutcome, String>> {
        match self.rx.try_recv() {
            Ok(Ok(outcome)) => Some(Ok(outcome)),
            Ok(Err(pinned)) => Some(Err(format_pinned_error(&pinned))),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("live scheduler exited during drain".to_string()))
            }
        }
    }
}

fn format_pinned_error(pinned: &[u64]) -> String {
    let list = pinned
        .iter()
        .map(|pid| format!("p{pid}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "old generation still pinned by process(es) {list}; pass --force-purge to terminate them"
    )
}

pub struct PendingActivateHandle {
    rx: Receiver<Result<u64, String>>,
}

impl PendingActivateHandle {
    pub fn try_poll(&self) -> Option<Result<u64, String>> {
        match self.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("live scheduler exited during activation".to_string()))
            }
        }
    }
}

impl CodeUpgradeHandle {
    pub fn start_drain_old(
        &self,
        timeout_ms: u64,
        force_purge: bool,
    ) -> Result<PendingDrainHandle, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(UpgradeCommand::DrainOld {
                timeout_ms,
                force_purge,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err("live scheduler is no longer running".to_string());
        }
        self.wake.notify();
        Ok(PendingDrainHandle { rx: reply_rx })
    }

    pub fn drain_old(&self, timeout_ms: u64, force_purge: bool) -> Result<DrainOutcome, String> {
        let handle = self.start_drain_old(timeout_ms, force_purge)?;
        match handle.rx.recv() {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(pinned)) => Err(format_pinned_error(&pinned)),
            Err(_) => Err("live scheduler exited during drain".to_string()),
        }
    }

    pub fn start_activate(
        &self,
        wire: Vec<u8>,
        main_fn: u32,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    ) -> Result<PendingActivateHandle, String> {
        self.start_activation(
            UpgradeInput::Wire(wire),
            main_fn,
            actors_by_name,
            external_actors,
        )
    }

    pub fn start_prepared(
        &self,
        code: PreparedUpgrade,
        main_fn: u32,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    ) -> Result<PendingActivateHandle, String> {
        self.start_activation(
            UpgradeInput::Prepared(Box::new(code)),
            main_fn,
            actors_by_name,
            external_actors,
        )
    }

    fn start_activation(
        &self,
        code: UpgradeInput,
        main_fn: u32,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    ) -> Result<PendingActivateHandle, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(UpgradeCommand::Activate {
                code,
                main_fn,
                actors_by_name,
                external_actors,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err("live scheduler is no longer running".to_string());
        }
        self.wake.notify();
        Ok(PendingActivateHandle { rx: reply_rx })
    }

    pub fn activate(
        &self,
        wire: Vec<u8>,
        main_fn: u32,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
    ) -> Result<u64, String> {
        let handle = self.start_activate(wire, main_fn, actors_by_name, external_actors)?;
        match handle.rx.recv() {
            Ok(res) => res,
            Err(_) => Err("live scheduler exited during activation".to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_bytecode::{
        AnchorExpectation, BYTECODE_FLAGS_NONE, BYTECODE_MAGIC, BYTECODE_MAJOR, BYTECODE_MINOR,
        BytecodeFile, ConstantDef, ConstantValue, DebugEntry, FunctionDef, FunctionKind, GlobalDef,
        Header, ModuleDef, NO_INDEX, TypeDef, TypeKind, types::TypeTable,
    };
    use mo_def::Opcode;

    #[test]
    fn upgrade_input_init_rejects_looping_global_initializer() {
        let unit_ty = TypeDef {
            kind: TypeKind::Unit,
            parameters: Vec::new(),
            result: NO_INDEX,
            function: NO_INDEX,
            capability: None,
            name_idx: None,
            name: None,
            fields: Vec::new(),
            cases: Vec::new(),
            is_reference: false,
            has_fields: false,
        };
        let types = TypeTable::finish(
            vec![
                unit_ty.clone(),
                TypeDef {
                    kind: TypeKind::Bool,
                    ..unit_ty
                },
            ],
            Vec::new(),
        )
        .expect("types");
        let code = vec![
            u32::from(Opcode::Const.number()),
            1,
            1,
            u32::from(Opcode::Branch.number()),
            1,
            3,
            7,
            u32::from(Opcode::Const.number()),
            0,
            0,
            u32::from(Opcode::SetGlobal.number()),
            0,
            0,
            u32::from(Opcode::Ret.number()),
            0,
        ];
        let raw = BytecodeFile {
            header: Header {
                magic: BYTECODE_MAGIC,
                major: BYTECODE_MAJOR,
                minor: BYTECODE_MINOR,
                flags: BYTECODE_FLAGS_NONE,
                checksum: 0,
            },
            program_checksum: 0,
            strings: vec![
                "Main".to_string(),
                "Main.init".to_string(),
                "Main.g".to_string(),
            ],
            types,
            constants: vec![
                ConstantDef {
                    ty: 0,
                    value: ConstantValue::Immediate64(0u64.to_le_bytes()),
                },
                ConstantDef {
                    ty: 1,
                    value: ConstantValue::Immediate64(1u64.to_le_bytes()),
                },
            ],
            globals: vec![GlobalDef {
                ty: 0,
                name: 2,
                module: 0,
            }],
            init: vec![0],
            functions: vec![FunctionDef {
                name: 1,
                module: 0,
                kind: FunctionKind::Init,
                spec_code: false,
                parameters: Vec::new(),
                result_type: 0,
                capture_types: Vec::new(),
                register_types: vec![0, 1],
                code,
            }],
            code_offsets: Vec::new(),
            modules: vec![ModuleDef {
                name: 0,
                capability_mask: 0,
                types: Vec::new(),
                functions: vec![0],
                globals: vec![0],
            }],
            files: Vec::new(),
            debug: vec![DebugEntry {
                spans: Vec::new(),
                names: Vec::new(),
                text: NO_INDEX,
                file: NO_INDEX,
                start: 0,
                end: 0,
                subject: NO_INDEX,
                expectation: AnchorExpectation::NotAnchor,
                lines: Vec::new(),
            }],
            services: Vec::new(),
        };
        let verified = mo_bytecode::verify_file(&raw).expect("verify looping init");
        let prepared = PreparedUpgrade {
            file: verified,
            #[cfg(feature = "jit")]
            native: Default::default(),
        };
        let err = UpgradeInput::Prepared(Box::new(prepared))
            .init(Limits::default(), Engine::Vm)
            .err()
            .expect("looping upgrade init must fail within MO_LIMIT_UPGRADE_RESTART_WORK");
        assert!(
            err.contains("out of work") || err.contains("budget"),
            "unexpected error: {err}"
        );
    }
}
