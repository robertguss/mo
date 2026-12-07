use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};

use crate::ActorBackend;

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
        wire: Vec<u8>,
        main_fn: u32,
        actors_by_name: HashMap<String, u32>,
        external_actors: HashMap<u32, Arc<dyn ActorBackend>>,
        reply: SyncSender<Result<u64, String>>,
    },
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
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(UpgradeCommand::Activate {
                wire,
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
