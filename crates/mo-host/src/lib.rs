#![forbid(unsafe_code)]

//! Capability abstraction and real/fake implementations (`Args`, `Env`, `Console`,
//! `Files`, `ReadFiles`, `Files.File`, `Clock`, `Random`, `SecureRandom`,
//! `Network`, `Connection`, `Sqlite`, `Sqlite.Database`, `Command`, `Display`,
//! `Display.Window`).

pub mod chaos;
mod clock_random;
mod command;
pub mod confine;
mod display;
mod fake_files;
mod files_common;
mod network;
#[cfg(unix)]
mod real_files;
pub mod relay;
pub mod relay_json;
#[cfg(test)]
mod slice1d_tests;
mod sqlite;
pub mod trace;
pub mod trace_file;
pub mod websocket;
mod worker;
pub use worker::{WorkerCapability, WorkerHost};

use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::rc::Rc;

use mo_bytecode::types::TypeTable;
use mo_bytecode::{Capability, TypeKind};
use mo_def::HostOpId;
use mo_def::limits::MO_LIMIT_VALUE_BYTES;
use mo_heap::table::MoMap;
use mo_heap::{Heap, HeapError, Value};

use fake_files::{FakeFolderCap, FakeOpenFileCap};
#[cfg(unix)]
use real_files::{RealFolder, RealOpenFile, ResolverState};

pub use mo_gui::DisplayInspectRegistry;
#[cfg(unix)]
pub use mo_gui::DisplayInspectServer;
pub use network::{OutboundError, OutboundStream};
#[cfg(unix)]
pub use real_files::open_confined_file;
#[cfg(unix)]
pub use sqlite::SqlitePool;
pub use trace::{ReplayHandleCap, TraceMode, TracePlayer, TraceRecorder};

#[expect(
    clippy::expect_used,
    reason = "verified bytecode guarantees capability value matches host operation"
)]
pub(crate) fn downcast_cap<'a, T: 'static>(v: &'a Value, expected: &'static str) -> &'a T {
    v.as_capability().inner.downcast_ref::<T>().expect(expected)
}

pub(crate) fn try_downcast_cap<T: 'static>(v: &Value) -> Option<&T> {
    if !matches!(v, Value::Ref(_)) {
        return None;
    }
    let mo_heap::HeapObj::Capability(cap) = v.as_heap_ref().obj() else {
        return None;
    };
    cap.inner.downcast_ref::<T>()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    Bug {
        reason: &'static str,
        detail: Option<String>,
    },
    Internal {
        reason: &'static str,
    },
    OutOfMemory {
        value_bytes_limit: bool,
    },
    UnimplementedCapability(Capability),
}

impl From<HeapError> for HostError {
    fn from(_: HeapError) -> Self {
        Self::OutOfMemory {
            value_bytes_limit: false,
        }
    }
}

pub(crate) struct HandleCounter(std::sync::atomic::AtomicU32);

impl HandleCounter {
    fn new(count: u32) -> Self {
        Self(std::sync::atomic::AtomicU32::new(count))
    }

    fn get(&self) -> u32 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn reserve(&self, limit: u64, reason: &'static str) -> Result<(), HostError> {
        use std::sync::atomic::Ordering;
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (u64::from(count) < limit).then(|| count + 1)
            })
            .map(|_| ())
            .map_err(|_| HostError::Bug {
                reason,
                detail: None,
            })
    }

    fn release(&self) {
        let count = self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        debug_assert!(count > 0);
    }
}

pub(crate) struct HandleReservation<'a> {
    counter: &'a std::sync::Arc<HandleCounter>,
    reserved: bool,
}

impl<'a> HandleReservation<'a> {
    pub(crate) fn acquire(
        counter: &'a std::sync::Arc<HandleCounter>,
        limit: u64,
        reason: &'static str,
    ) -> Result<Self, HostError> {
        counter.reserve(limit, reason)?;
        Ok(Self {
            counter,
            reserved: true,
        })
    }

    pub(crate) fn retain(mut self) -> std::sync::Arc<HandleCounter> {
        self.reserved = false;
        std::sync::Arc::clone(self.counter)
    }
}

impl Drop for HandleReservation<'_> {
    fn drop(&mut self) {
        if self.reserved {
            self.counter.release();
        }
    }
}

struct ArgsState {
    list: Value,
}

struct EnvState {
    map: Value,
}

struct FakeConsoleState {
    input: io::Cursor<Vec<u8>>,
    line_ends: Option<VecDeque<u64>>,
    written: Option<Vec<u8>>,
    printed: Vec<String>,
    printed_errors: Vec<String>,
}

impl FakeConsoleState {
    fn from_lines(lines: Vec<String>) -> Self {
        let mut bytes = Vec::new();
        let mut ends = VecDeque::with_capacity(lines.len());
        for line in lines {
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
            ends.push_back(bytes.len() as u64);
        }
        Self {
            line_ends: Some(ends),
            ..Self::from_bytes(bytes)
        }
    }

    fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            input: io::Cursor::new(bytes),
            line_ends: None,
            written: Some(Vec::new()),
            printed: Vec::new(),
            printed_errors: Vec::new(),
        }
    }

    fn read_line(
        &mut self,
        heap: &Heap,
        types: &TypeTable,
        result_ty: u32,
    ) -> Result<Value, HostError> {
        let Some(ends) = &mut self.line_ends else {
            return read_console_line(&mut self.input, heap, types, result_ty);
        };
        let position = self.input.position();
        while ends.front().is_some_and(|&end| end <= position) {
            ends.pop_front();
        }
        let Some(end) = ends.pop_front() else {
            return Ok(heap.make_option(types, result_ty, None)?);
        };
        let bytes = &self.input.get_ref()[position as usize..end as usize - 1];
        let line = heap.alloc_text(String::from_utf8_lossy(bytes).into_owned())?;
        self.input.set_position(end);
        Ok(heap.make_option(types, result_ty, Some(line))?)
    }
}

enum ConsoleState {
    Real,
    Fake(RefCell<FakeConsoleState>),
}

pub(crate) enum FolderCap {
    #[cfg(unix)]
    Real(Rc<RealFolder>),
    Fake(FakeFolderCap),
}

pub(crate) enum OpenFileCap {
    #[cfg(unix)]
    Real(RealOpenFile),
    Fake(FakeOpenFileCap),
}

/// Initial state for constructing a fake capability (`src/host/host.c:mo_host_fake_restore`).
pub enum FakeCapInit {
    /// `Args` capability backed by a `List Text` value.
    Args(Value),
    /// `Env` capability backed by a `Map Text Text` value.
    Env(Value),
    /// `Console` capability with pre-seeded input lines.
    Console { input: Vec<String> },
    /// `Files` capability backed by an in-memory file and folder tree.
    Files {
        files: Vec<(String, Vec<u8>)>,
        folders: Vec<String>,
    },
    /// `ReadFiles` capability backed by an in-memory file and folder tree.
    ReadFiles {
        files: Vec<(String, Vec<u8>)>,
        folders: Vec<String>,
    },
    /// `Clock` capability fixed at `time_us` microseconds since epoch.
    Clock { time_us: i64 },
    /// `Random` capability seeded from `seed`.
    Random { seed: i64 },
    /// `SecureRandom` capability seeded from `seed`.
    SecureRandom { seed: i64 },
    /// `Network` capability backed by a `Map Text (Map Bytes Bytes)` value.
    Network(Value),
    /// `Sqlite` capability backed by an optional `Map Text Bytes` value.
    Sqlite(Option<Value>),
    /// `Command` capability backed by a `Map Bytes Bytes` value.
    Command(Value),
    /// `Display` capability backed by a `List Bytes` scripted event value.
    Display(Value),
}

/// Real I/O handles and OS context for a process.
pub struct HostContext {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    input: Box<dyn BufRead>,
    output: Box<dyn Write>,
    errors: Box<dyn Write>,
    terminal_input: bool,
    #[cfg(unix)]
    root_fd: Option<OwnedFd>,
    #[cfg(unix)]
    state_fd: Option<OwnedFd>,
    #[cfg(unix)]
    assets_fd: Option<OwnedFd>,
    #[cfg(unix)]
    resolver: ResolverState,
    #[cfg(unix)]
    sqlite_pool: Option<SqlitePool>,
    open_folders: std::sync::Arc<crate::HandleCounter>,
    open_files: std::sync::Arc<crate::HandleCounter>,
    open_connections: std::sync::Arc<crate::HandleCounter>,
    open_databases: std::sync::Arc<crate::HandleCounter>,
    open_processes: std::sync::Arc<crate::HandleCounter>,
    open_windows: std::sync::Arc<crate::HandleCounter>,
    display_manager: Rc<RefCell<mo_gui::DisplayManager>>,
    allowed_hosts: Option<Vec<network::TargetRule>>,
    authorized_sse_relays: HashSet<[u8; 32]>,
    read_only_sandbox: bool,
    started: bool,
    trace_mode: Option<TraceMode>,
    task_parallel: bool,
    task_inline: bool,
    task_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    task_input: Option<std::sync::Arc<std::sync::Mutex<BufReader<io::Stdin>>>>,
    chaos: Option<chaos::ChaosController>,
}

impl HostContext {
    pub fn stdio(args: Vec<String>, env: Vec<(String, String)>) -> Self {
        Self {
            args,
            env,
            input: Box::new(BufReader::new(io::stdin())),
            output: Box::new(io::stdout()),
            errors: Box::new(io::stderr()),
            terminal_input: io::IsTerminal::is_terminal(&io::stdin()),
            #[cfg(unix)]
            root_fd: None,
            #[cfg(unix)]
            state_fd: None,
            #[cfg(unix)]
            assets_fd: None,
            #[cfg(unix)]
            resolver: ResolverState::new(),
            #[cfg(unix)]
            sqlite_pool: None,
            open_folders: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_files: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_connections: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_databases: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_processes: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_windows: std::sync::Arc::new(crate::HandleCounter::new(0)),
            display_manager: Rc::new(RefCell::new(mo_gui::DisplayManager::new())),
            allowed_hosts: None,
            authorized_sse_relays: HashSet::new(),
            read_only_sandbox: false,
            started: false,
            trace_mode: None,
            chaos: None,
            task_parallel: false,
            task_inline: false,
            task_cancel: None,
            task_input: None,
        }
    }

    pub fn enable_parallel_tasks(&mut self) {
        self.task_parallel = true;
        self.task_input = Some(std::sync::Arc::new(std::sync::Mutex::new(BufReader::new(
            io::stdin(),
        ))));
    }

    pub fn set_inline_tasks(&mut self, inline: bool) -> bool {
        std::mem::replace(&mut self.task_inline, inline)
    }

    pub fn tasks_are_inline(&self) -> bool {
        self.task_inline
    }

    pub fn parallel_tasks_enabled(&self) -> bool {
        self.task_parallel && self.trace_player().is_none()
    }

    /// Creates a stdio host context rooted at `root_dir` for real `Files` / `ReadFiles` /
    /// `Command` / `Sqlite`.
    #[cfg(unix)]
    pub fn stdio_with_root(
        args: Vec<String>,
        env: Vec<(String, String)>,
        root_dir: Option<&Path>,
    ) -> Result<Self, String> {
        Self::stdio_with_roots(args, env, root_dir, None)
    }

    /// Creates a stdio host context with optional `--root` and `--state-dir` folders.
    #[cfg(unix)]
    pub fn stdio_with_roots(
        args: Vec<String>,
        env: Vec<(String, String)>,
        root_dir: Option<&Path>,
        state_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let root_fd = match root_dir {
            Some(p) => Some(real_files::open_root_dir(p)?),
            None => None,
        };
        let state_fd = match state_dir {
            Some(p) => Some(real_files::open_root_dir(p)?),
            None => None,
        };
        Ok(Self {
            root_fd,
            state_fd,
            ..Self::stdio(args, env)
        })
    }

    #[cfg(unix)]
    pub fn set_bundled_assets(&mut self, path: &Path) -> Result<(), String> {
        self.assets_fd = Some(real_files::open_root_dir(path)?);
        Ok(())
    }

    pub fn with_io<R, W1, W2>(
        args: Vec<String>,
        env: Vec<(String, String)>,
        input: R,
        output: W1,
        errors: W2,
    ) -> Self
    where
        R: Read + 'static,
        W1: Write + 'static,
        W2: Write + 'static,
    {
        Self {
            args,
            env,
            input: Box::new(BufReader::new(input)),
            output: Box::new(output),
            errors: Box::new(errors),
            terminal_input: false,
            #[cfg(unix)]
            root_fd: None,
            #[cfg(unix)]
            state_fd: None,
            #[cfg(unix)]
            assets_fd: None,
            #[cfg(unix)]
            resolver: ResolverState::new(),
            #[cfg(unix)]
            sqlite_pool: None,
            open_folders: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_files: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_connections: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_databases: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_processes: std::sync::Arc::new(crate::HandleCounter::new(0)),
            open_windows: std::sync::Arc::new(crate::HandleCounter::new(0)),
            display_manager: Rc::new(RefCell::new(mo_gui::DisplayManager::new())),
            allowed_hosts: None,
            authorized_sse_relays: HashSet::new(),
            read_only_sandbox: false,
            started: false,
            trace_mode: None,
            chaos: None,
            task_parallel: false,
            task_inline: false,
            task_cancel: None,
            task_input: None,
        }
    }

    /// Restricts `Network` capabilities allocated by this host context to `hosts`.
    pub fn set_allowed_hosts(&mut self, hosts: &[String]) -> Result<(), String> {
        self.allowed_hosts = Some(network::parse_allowed_hosts(hosts)?);
        Ok(())
    }

    /// Reports whether this exact serialized directive was authorized in this host context.
    #[must_use]
    pub fn is_sse_relay_authorized(&self, directive: &str) -> bool {
        let digest: [u8; 32] = Sha256::digest(directive.as_bytes()).into();
        self.authorized_sse_relays.contains(&digest)
    }

    /// Refuses writable (`Files`, `Sqlite`, `Command`) capability creation in read-only sandboxes.
    pub fn set_read_only_sandbox(&mut self, read_only: bool) {
        self.read_only_sandbox = read_only;
    }

    /// Attaches a flight recorder to this host context.
    pub fn set_trace_recorder(&mut self, recorder: TraceRecorder) {
        self.trace_mode = Some(TraceMode::Record(recorder));
    }

    /// Attaches a flight replay player to this host context.
    pub fn set_trace_player(&mut self, player: TracePlayer) {
        self.trace_mode = Some(TraceMode::Replay(player));
    }

    #[must_use]
    pub fn trace_recorder(&self) -> Option<TraceRecorder> {
        match &self.trace_mode {
            Some(TraceMode::Record(r)) => Some(r.clone()),
            _ => None,
        }
    }

    #[must_use]
    pub fn trace_player(&self) -> Option<TracePlayer> {
        match &self.trace_mode {
            Some(TraceMode::Replay(p)) => Some(p.clone()),
            _ => None,
        }
    }

    pub fn set_chaos(&mut self, controller: chaos::ChaosController) {
        self.chaos = Some(controller);
    }

    #[must_use]
    pub fn chaos(&self) -> Option<chaos::ChaosController> {
        self.chaos.clone()
    }

    #[must_use]
    pub fn recorded_chaos_faults(&self) -> Vec<chaos::ChaosFaultEvent> {
        self.chaos
            .as_ref()
            .map_or_else(Vec::new, chaos::ChaosController::recorded_faults)
    }

    #[cfg(unix)]
    pub fn set_root_dir(&mut self, root_dir: &Path) -> Result<(), String> {
        self.root_fd = Some(real_files::open_root_dir(root_dir)?);
        Ok(())
    }

    #[cfg(unix)]
    pub fn set_state_dir(&mut self, state_dir: &Path) -> Result<(), String> {
        self.state_fd = Some(real_files::open_root_dir(state_dir)?);
        Ok(())
    }

    #[cfg(unix)]
    pub fn set_force_fallback(&mut self, force: bool) {
        self.resolver.force_fallback = force;
    }

    /// Attaches a per-worker reusable SQLite connection pool to this host context.
    #[cfg(unix)]
    pub fn set_sqlite_pool(&mut self, pool: SqlitePool) {
        self.sqlite_pool = Some(pool);
    }

    pub fn set_display_inspector(
        &mut self,
        registry: std::sync::Arc<std::sync::Mutex<mo_gui::DisplayInspectRegistry>>,
    ) {
        self.display_manager.borrow_mut().set_inspector(registry);
    }

    pub fn open_folders(&self) -> u32 {
        self.open_folders.get()
    }

    pub fn open_files(&self) -> u32 {
        self.open_files.get()
    }

    pub fn open_connections(&self) -> u32 {
        self.open_connections.get()
    }

    pub fn open_databases(&self) -> u32 {
        self.open_databases.get()
    }

    pub fn open_windows(&self) -> u32 {
        self.open_windows.get()
    }

    fn ensure_started(&mut self) {
        if !self.started {
            #[cfg(unix)]
            real_files::raise_nofile_limit_best_effort();
            self.started = true;
        }
    }

    fn use_console_input<T>(&mut self, read: impl FnOnce(&mut dyn BufRead) -> T) -> T {
        use std::sync::TryLockError;
        let Some(shared) = &self.task_input else {
            return read(&mut self.input);
        };
        if let Some(cancel) = &self.task_cancel {
            loop {
                match shared.try_lock() {
                    Ok(lock) => return read(&mut worker::WorkerInput::new(lock, cancel)),
                    Err(TryLockError::Poisoned(poisoned)) => {
                        return read(&mut worker::WorkerInput::new(poisoned.into_inner(), cancel));
                    }
                    Err(TryLockError::WouldBlock) => {
                        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                            return read(&mut io::empty());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
        }
        let mut lock = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read(&mut *lock)
    }

    #[cfg(unix)]
    fn ensure_root_fd(&mut self) -> Result<&OwnedFd, HostError> {
        if let Some(ref fd) = self.root_fd {
            return Ok(fd);
        }
        let fd = real_files::open_root_dir(Path::new(".")).map_err(|_| HostError::Internal {
            reason: "could not open the starting folder",
        })?;
        Ok(self.root_fd.insert(fd))
    }

    #[cfg(unix)]
    fn ensure_sqlite_fd(&mut self) -> Result<&OwnedFd, HostError> {
        if let Some(ref fd) = self.state_fd {
            return Ok(fd);
        }
        self.ensure_root_fd()
    }

    pub fn make_real_capability(
        &mut self,
        heap: &Heap,
        types: &TypeTable,
        ty: u32,
    ) -> Result<Value, HostError> {
        self.ensure_started();
        #[expect(
            clippy::expect_used,
            reason = "verified bytecode guarantees capability type specifies kind"
        )]
        let cap = types
            .get(ty)
            .capability
            .expect("capability type must specify capability kind");
        if matches!(self.trace_mode, Some(TraceMode::Replay(_))) {
            return Ok(heap.alloc_capability(cap, ty, Rc::new(ReplayHandleCap { id: 0 }))?);
        }
        if self.read_only_sandbox
            && matches!(
                cap,
                Capability::Files
                    | Capability::Sqlite
                    | Capability::Command
                    | Capability::Display
                    | Capability::Window
            )
        {
            return Err(HostError::UnimplementedCapability(cap));
        }
        match cap {
            Capability::Args => {
                let mut items = VecDeque::with_capacity(self.args.len());
                for a in &self.args {
                    items.push_back(heap.alloc_text(a.clone())?);
                }
                let list = heap.alloc_list(items)?;
                Ok(heap.alloc_capability(cap, ty, Rc::new(ArgsState { list }))?)
            }
            Capability::Env => {
                let text_ty = find_text_type(types).unwrap_or(0);
                let mut map = MoMap::new(text_ty, text_ty);
                for (k, v) in &self.env {
                    let kv = heap.alloc_text(k.clone())?;
                    let vv = heap.alloc_text(v.clone())?;
                    map.set(types, heap, kv, vv)?;
                }
                let map_val = heap.alloc_map(map)?;
                Ok(heap.alloc_capability(cap, ty, Rc::new(EnvState { map: map_val }))?)
            }
            Capability::Console => {
                Ok(heap.alloc_capability(cap, ty, Rc::new(ConsoleState::Real))?)
            }
            #[cfg(unix)]
            Capability::Files | Capability::ReadFiles => {
                let open_folders = std::sync::Arc::clone(&self.open_folders);
                let root_fd = if cap == Capability::ReadFiles
                    && let Some(fd) = &self.assets_fd
                {
                    fd
                } else {
                    self.ensure_root_fd()?
                };
                real_files::make_real_folder_cap(heap, &open_folders, root_fd.as_fd(), cap, ty)
            }
            Capability::Clock => clock_random::make_real_clock(heap, ty),
            Capability::Random => clock_random::make_real_random(heap, ty),
            Capability::SecureRandom => clock_random::make_real_secure_random(heap, ty),
            Capability::Network => {
                network::make_real_network_restricted(heap, ty, self.allowed_hosts.clone())
            }
            #[cfg(unix)]
            Capability::Sqlite => {
                let open_folders = std::sync::Arc::clone(&self.open_folders);
                let sqlite_fd = self.ensure_sqlite_fd()?;
                sqlite::make_real_sqlite(heap, &open_folders, sqlite_fd.as_fd(), ty)
            }
            #[cfg(unix)]
            Capability::Command => {
                let open_folders = std::sync::Arc::clone(&self.open_folders);
                let root_fd = self.ensure_root_fd()?;
                command::make_real_command(heap, &open_folders, root_fd.as_fd(), ty)
            }
            Capability::Display => {
                display::make_real_display(heap, ty, Rc::clone(&self.display_manager))
            }
            other => Err(HostError::UnimplementedCapability(other)),
        }
    }

    /// Restores a fake capability value from `init` (`src/host/host.c:mo_host_fake_restore`).
    pub fn restore_fake_capability(
        &mut self,
        heap: &Heap,
        ty: u32,
        init: FakeCapInit,
    ) -> Result<Value, HostError> {
        match init {
            FakeCapInit::Args(list) => {
                Ok(heap.alloc_capability(Capability::Args, ty, Rc::new(ArgsState { list }))?)
            }
            FakeCapInit::Env(map) => {
                Ok(heap.alloc_capability(Capability::Env, ty, Rc::new(EnvState { map }))?)
            }
            FakeCapInit::Console { input } => {
                let state = ConsoleState::Fake(RefCell::new(FakeConsoleState::from_lines(input)));
                Ok(heap.alloc_capability(Capability::Console, ty, Rc::new(state))?)
            }
            FakeCapInit::Files { files, folders } => fake_files::files_in_memory_with_folders(
                heap,
                Capability::Files,
                ty,
                &files,
                &folders,
            ),
            FakeCapInit::ReadFiles { files, folders } => fake_files::files_in_memory_with_folders(
                heap,
                Capability::ReadFiles,
                ty,
                &files,
                &folders,
            ),
            FakeCapInit::Clock { time_us } => clock_random::make_fixed_clock(heap, ty, time_us),
            FakeCapInit::Random { seed } => clock_random::make_seeded_random(heap, ty, seed),
            FakeCapInit::SecureRandom { seed } => {
                clock_random::make_seeded_secure_random(heap, ty, seed)
            }
            FakeCapInit::Network(peers) => network::network_fake(heap, ty, peers),
            FakeCapInit::Sqlite(map) => sqlite::sqlite_fake(heap, ty, map.as_ref()),
            FakeCapInit::Command(replies) => command::command_fake(heap, ty, replies),
            FakeCapInit::Display(events) => {
                display::display_fake(heap, ty, &events, Rc::clone(&self.display_manager))
            }
        }
    }

    pub fn call(
        &mut self,
        heap: &Heap,
        types: &TypeTable,
        op: HostOpId,
        result_ty: u32,
        args: &[Value],
    ) -> Result<Value, HostError> {
        self.call_typed(heap, types, op, result_ty, args, &[])
    }

    /// Host operation dispatch with static argument types for flight recording and replay.
    pub fn call_typed(
        &mut self,
        heap: &Heap,
        types: &TypeTable,
        op: HostOpId,
        result_ty: u32,
        args: &[Value],
        arg_types: &[u32],
    ) -> Result<Value, HostError> {
        let mode = self.trace_mode.clone();
        if let Some(TraceMode::Replay(player)) = &mode {
            return player.replay_host_call(heap, types, op, result_ty);
        }
        let res = self.dispatch(heap, types, op, result_ty, args);
        if let Some(TraceMode::Record(recorder)) = &mode {
            recorder.record_host_op(types, op, result_ty, arg_types, args, &res);
        }
        res
    }

    fn chaos_error_value(
        heap: &Heap,
        types: &TypeTable,
        op: HostOpId,
        result_ty: u32,
        args: &[Value],
    ) -> Result<Value, HostError> {
        match op {
            HostOpId::NetworkConnect
            | HostOpId::NetworkConnectSecure
            | HostOpId::ConnectionSend
            | HostOpId::ConnectionReceive => network::chaos_net_error(heap, types, result_ty, op),
            HostOpId::SqliteRun
            | HostOpId::SqliteQuery
            | HostOpId::SqliteExecuteRaw
            | HostOpId::SqliteExecBatch => sqlite::chaos_sqlite_error(heap, types, result_ty),
            _ => files_common::make_file_error(
                heap,
                types,
                result_ty,
                &args[1],
                files_common::FileProblem::failed("chaos injected I/O error"),
            ),
        }
    }

    fn chaos_fake_target(op: HostOpId, args: &[Value]) -> bool {
        match op {
            HostOpId::NetworkConnect
            | HostOpId::NetworkConnectSecure
            | HostOpId::ConnectionSend
            | HostOpId::ConnectionReceive => network::chaos_net_fake(args, op),
            HostOpId::SqliteRun
            | HostOpId::SqliteQuery
            | HostOpId::SqliteExecuteRaw
            | HostOpId::SqliteExecBatch => sqlite::chaos_sqlite_fake(args, op),
            HostOpId::FilesWriteText
            | HostOpId::FilesAppendText
            | HostOpId::FilesWriteBytes
            | HostOpId::FilesOpen => matches!(
                args[0].as_capability().inner.downcast_ref::<FolderCap>(),
                Some(FolderCap::Fake(_))
            ),
            HostOpId::FilesWriteAt => matches!(
                args[0].as_capability().inner.downcast_ref::<OpenFileCap>(),
                Some(OpenFileCap::Fake(_))
            ),
            _ => false,
        }
    }

    fn chaos_injectable(op: HostOpId) -> bool {
        matches!(
            op,
            HostOpId::NetworkConnect
                | HostOpId::NetworkConnectSecure
                | HostOpId::ConnectionSend
                | HostOpId::ConnectionReceive
                | HostOpId::SqliteRun
                | HostOpId::SqliteQuery
                | HostOpId::SqliteExecuteRaw
                | HostOpId::SqliteExecBatch
                | HostOpId::FilesWriteText
                | HostOpId::FilesAppendText
                | HostOpId::FilesWriteBytes
                | HostOpId::FilesOpen
                | HostOpId::FilesWriteAt
        )
    }

    fn dispatch(
        &mut self,
        heap: &Heap,
        types: &TypeTable,
        op: HostOpId,
        result_ty: u32,
        args: &[Value],
    ) -> Result<Value, HostError> {
        if let Some(first) = args.first()
            && let Some(wrapped) = try_downcast_cap::<chaos::ChaosCap>(first)
        {
            if Self::chaos_injectable(op) && wrapped.state.borrow_mut().fires() {
                return Self::chaos_error_value(heap, types, op, result_ty, args);
            }
            let mut inner_args = args.to_vec();
            inner_args[0] = wrapped.inner.clone();
            let inner_result = self.dispatch(heap, types, op, result_ty, &inner_args)?;
            if op == HostOpId::SqliteOpen
                && let Value::ChoiceRef { tag, payload } = &inner_result
                && *tag == files_common::find_case_tag(types, result_ty, "Ok")
                && let mo_heap::HeapObj::Capability(cap) = payload.obj()
            {
                let db_value = Value::Ref(payload.clone());
                let shared_state = Rc::clone(&wrapped.state);
                let db_wrapped = chaos::ChaosCap {
                    inner: db_value,
                    state: shared_state,
                };
                let wrapped_db =
                    heap.alloc_capability(cap.kind, cap.type_idx, Rc::new(db_wrapped))?;
                return Ok(heap.make_case(types, result_ty, *tag, vec![wrapped_db])?);
            }
            return Ok(inner_result);
        }
        if Self::chaos_injectable(op)
            && let Some(controller) = self.chaos.clone()
            && Self::chaos_fake_target(op, args)
        {
            let info = op.info();
            let kind = format!("{}.{}", info.module, info.name);
            if controller.offer_fault(&kind, "injected fault") {
                return Self::chaos_error_value(heap, types, op, result_ty, args);
            }
        }
        match op {
            HostOpId::ArgsList => {
                let state = downcast_cap::<ArgsState>(&args[0], "Args capability");
                Ok(state.list.clone())
            }
            HostOpId::ArgsOf => {
                let state = ArgsState {
                    list: args[0].clone(),
                };
                Ok(heap.alloc_capability(Capability::Args, result_ty, Rc::new(state))?)
            }
            HostOpId::EnvGet => {
                let state = downcast_cap::<EnvState>(&args[0], "Env capability");
                let found = state
                    .map
                    .as_map()
                    .get(types, heap.hash_key(), &args[1])
                    .cloned();
                Ok(heap.make_option(types, result_ty, found)?)
            }
            HostOpId::EnvToMap => {
                let state = downcast_cap::<EnvState>(&args[0], "Env capability");
                Ok(state.map.clone())
            }
            HostOpId::EnvOf => {
                let state = EnvState {
                    map: args[0].clone(),
                };
                Ok(heap.alloc_capability(Capability::Env, result_ty, Rc::new(state))?)
            }
            HostOpId::ConsolePrint
            | HostOpId::ConsoleError
            | HostOpId::ConsoleWrite
            | HostOpId::ConsoleWriteError
            | HostOpId::ConsoleWriteBytes => {
                let state = downcast_cap::<ConsoleState>(&args[0], "Console capability");
                let is_error = matches!(op, HostOpId::ConsoleError | HostOpId::ConsoleWriteError);
                let line = matches!(op, HostOpId::ConsolePrint | HostOpId::ConsoleError);
                let bytes = if op == HostOpId::ConsoleWriteBytes {
                    args[1].as_bytes()
                } else {
                    args[1].as_text().as_bytes()
                };
                match state {
                    ConsoleState::Fake(fake) => {
                        let mut fake = fake.borrow_mut();
                        if line && is_error {
                            fake.printed_errors.push(args[1].as_text().to_string());
                        } else if line {
                            fake.printed.push(args[1].as_text().to_string());
                        }
                        if !is_error && let Some(written) = &mut fake.written {
                            let new_len = written
                                .len()
                                .saturating_add(bytes.len() + usize::from(line));
                            if new_len as u64 <= MO_LIMIT_VALUE_BYTES {
                                written.extend_from_slice(bytes);
                                if line {
                                    written.push(b'\n');
                                }
                            } else {
                                fake.written = None;
                            }
                        }
                    }
                    ConsoleState::Real => {
                        let writer = if is_error {
                            &mut self.errors
                        } else {
                            &mut self.output
                        };
                        let result = if line {
                            write_line_atomic(writer, bytes)
                        } else {
                            writer.write_all(bytes).and_then(|()| writer.flush())
                        };
                        result.map_err(console_output_error)?;
                    }
                }
                Ok(Value::Unit)
            }
            HostOpId::ConsoleFlush => {
                let state = downcast_cap::<ConsoleState>(&args[0], "Console capability");
                if matches!(state, ConsoleState::Real) {
                    self.output
                        .flush()
                        .and_then(|()| self.errors.flush())
                        .map_err(console_output_error)?;
                }
                Ok(Value::Unit)
            }
            HostOpId::ConsoleIsatty => {
                let state = downcast_cap::<ConsoleState>(&args[0], "Console capability");
                Ok(Value::Bool(
                    matches!(state, ConsoleState::Real) && self.terminal_input,
                ))
            }
            HostOpId::ConsoleReadLine => {
                let state = downcast_cap::<ConsoleState>(&args[0], "Console capability");
                match state {
                    ConsoleState::Fake(fake) => fake.borrow_mut().read_line(heap, types, result_ty),
                    ConsoleState::Real => self.use_console_input(|input| {
                        read_console_line(input, heap, types, result_ty)
                    }),
                }
            }
            HostOpId::ConsoleReadBytes => {
                let state = downcast_cap::<ConsoleState>(&args[0], "Console capability");
                let count = args[1].as_int();
                if count < 0 || count as u64 > mo_def::limits::MO_LIMIT_FILE_IO_BYTES {
                    return Err(HostError::Bug {
                        reason: "byte count outside the console read limit",
                        detail: None,
                    });
                }
                match state {
                    ConsoleState::Fake(fake) => {
                        read_console_bytes(&mut fake.borrow_mut().input, heap, count as usize)
                    }
                    ConsoleState::Real => self
                        .use_console_input(|input| read_console_bytes(input, heap, count as usize)),
                }
            }
            HostOpId::ConsoleWrittenBytes => {
                let state = downcast_cap::<ConsoleState>(&args[0], "Console capability");
                let ConsoleState::Fake(fake) = state else {
                    return Err(HostError::Bug {
                        reason: "console observation needs a fake",
                        detail: None,
                    });
                };
                let written = fake.borrow();
                let bytes = written.written.as_ref().ok_or(HostError::OutOfMemory {
                    value_bytes_limit: true,
                })?;
                Ok(heap.alloc_bytes(bytes.clone())?)
            }
            HostOpId::ConsolePrinted | HostOpId::ConsolePrintedErrors => {
                let is_err = op == HostOpId::ConsolePrintedErrors;
                let state = downcast_cap::<ConsoleState>(&args[0], "Console capability");
                match state {
                    ConsoleState::Real => Err(HostError::Bug {
                        reason: "console observation needs a fake",
                        detail: None,
                    }),
                    ConsoleState::Fake(fake) => {
                        let f = fake.borrow();
                        let src = if is_err {
                            &f.printed_errors
                        } else {
                            &f.printed
                        };
                        let mut items = VecDeque::with_capacity(src.len());
                        for line in src {
                            items.push_back(heap.alloc_text(line.clone())?);
                        }
                        Ok(heap.alloc_list(items)?)
                    }
                }
            }
            HostOpId::ConsoleFake | HostOpId::ConsoleFakeInput | HostOpId::ConsoleFakeBytes => {
                let fake = match op {
                    HostOpId::ConsoleFake => FakeConsoleState::from_bytes(Vec::new()),
                    HostOpId::ConsoleFakeInput => FakeConsoleState::from_lines(
                        args[0]
                            .as_list()
                            .iter()
                            .map(|value| value.as_text().to_string())
                            .collect(),
                    ),
                    HostOpId::ConsoleFakeBytes => {
                        FakeConsoleState::from_bytes(args[0].as_bytes().to_vec())
                    }
                    _ => unreachable!("unexpected Console constructor"),
                };
                let state = ConsoleState::Fake(RefCell::new(fake));
                Ok(heap.alloc_capability(Capability::Console, result_ty, Rc::new(state))?)
            }

            // Clock (3 ops)
            HostOpId::ClockFixed => {
                clock_random::make_fixed_clock(heap, result_ty, args[0].as_time())
            }
            HostOpId::ClockMonotonic => clock_random::clock_monotonic(&args[0]),
            HostOpId::ClockNow => clock_random::clock_now(&args[0]),
            HostOpId::ClockSleep => clock_random::clock_sleep(
                &args[0],
                args[1].as_duration(),
                self.task_cancel.as_deref(),
            ),

            // Random & SecureRandom (4 ops)
            HostOpId::RandomSeeded => {
                clock_random::make_seeded_random(heap, result_ty, args[0].as_int())
            }
            HostOpId::RandomInt => {
                clock_random::random_int(&args[0], args[1].as_int(), args[2].as_int())
            }
            HostOpId::SecurerandomSeeded => {
                clock_random::make_seeded_secure_random(heap, result_ty, args[0].as_int())
            }
            HostOpId::SecurerandomBytes => {
                clock_random::secure_random_bytes(heap, &args[0], args[1].as_int())
            }

            HostOpId::FilesInMemory | HostOpId::FilesInMemoryBytes => fake_files::files_in_memory(
                heap,
                types,
                result_ty,
                &args[0],
                op == HostOpId::FilesInMemoryBytes,
            ),
            HostOpId::FilesCrash => {
                let folder = downcast_cap::<FolderCap>(&args[0], "Files capability");
                match folder {
                    FolderCap::Fake(fake) => {
                        fake_files::files_crash(heap, result_ty, fake, args[1].as_int())
                    }
                    #[cfg(unix)]
                    FolderCap::Real(_) => Err(HostError::Bug {
                        reason: "Files.crash needs an in-memory fake",
                        detail: None,
                    }),
                }
            }
            HostOpId::NetworkWithChaos => {
                let rate = args[2].as_int();
                if !(0..=100).contains(&rate) {
                    return Err(HostError::Bug {
                        reason: "fault rate outside 0 to 100",
                        detail: None,
                    });
                }
                if !network::network_is_fake_val(&args[0]) {
                    return Err(HostError::Bug {
                        reason: "Network.with_chaos needs a fake",
                        detail: None,
                    });
                }
                let wrapped = chaos::ChaosCap {
                    inner: args[0].clone(),
                    state: Rc::new(std::cell::RefCell::new(chaos::ChaosRngState::new(
                        args[1].as_int() as u64,
                        rate as u8,
                    ))),
                };
                Ok(heap.alloc_capability(Capability::Network, result_ty, Rc::new(wrapped))?)
            }
            HostOpId::SqliteWithChaos => {
                let rate = args[2].as_int();
                if !(0..=100).contains(&rate) {
                    return Err(HostError::Bug {
                        reason: "fault rate outside 0 to 100",
                        detail: None,
                    });
                }
                if !sqlite::sqlite_is_fake_val(&args[0]) {
                    return Err(HostError::Bug {
                        reason: "Sqlite.with_chaos needs a fake",
                        detail: None,
                    });
                }
                let wrapped = chaos::ChaosCap {
                    inner: args[0].clone(),
                    state: Rc::new(std::cell::RefCell::new(chaos::ChaosRngState::new(
                        args[1].as_int() as u64,
                        rate as u8,
                    ))),
                };
                Ok(heap.alloc_capability(Capability::Sqlite, result_ty, Rc::new(wrapped))?)
            }
            HostOpId::ClockWithJitter => clock_random::make_jitter_clock(
                heap,
                result_ty,
                &args[0],
                args[1].as_int(),
                args[2].as_duration(),
            ),
            HostOpId::FilesReadText
            | HostOpId::FilesStatRaw
            | HostOpId::ReadfilesStatRaw
            | HostOpId::FilesRemoveFolder
            | HostOpId::FilesRemoveAll
            | HostOpId::FilesTempFolder
            | HostOpId::FilesReadBytes
            | HostOpId::FilesWriteText
            | HostOpId::FilesAppendText
            | HostOpId::FilesRemove
            | HostOpId::FilesMakeFolder
            | HostOpId::FilesList
            | HostOpId::FilesEntries
            | HostOpId::FilesExists
            | HostOpId::FilesWithin
            | HostOpId::FilesReadOnly
            | HostOpId::FilesWriteBytes
            | HostOpId::FilesRename
            | HostOpId::FilesOpen
            | HostOpId::ReadfilesReadText
            | HostOpId::ReadfilesReadBytes
            | HostOpId::ReadfilesList
            | HostOpId::ReadfilesEntries
            | HostOpId::ReadfilesExists
            | HostOpId::ReadfilesWithin
            | HostOpId::ReadfilesOpen => {
                let folder = downcast_cap::<FolderCap>(&args[0], "Files/ReadFiles capability");
                match folder {
                    FolderCap::Fake(fake) => fake_files::call_fake_folder(
                        heap,
                        types,
                        &self.open_files,
                        fake,
                        op,
                        result_ty,
                        args,
                    ),
                    #[cfg(unix)]
                    FolderCap::Real(real) => real_files::call_real_folder(
                        heap,
                        types,
                        &mut self.resolver,
                        &self.open_folders,
                        &self.open_files,
                        real,
                        op,
                        result_ty,
                        args,
                    ),
                }
            }
            HostOpId::FilesReadAt
            | HostOpId::FilesWriteAt
            | HostOpId::FilesSize
            | HostOpId::FilesTruncate
            | HostOpId::FilesSync
            | HostOpId::FilesLockShared
            | HostOpId::FilesLockExclusive
            | HostOpId::FilesUnlock => {
                let fh = downcast_cap::<OpenFileCap>(&args[0], "Files.File capability");
                match fh {
                    OpenFileCap::Fake(fake) => {
                        fake_files::call_fake_file(heap, types, fake, op, result_ty, args)
                    }
                    #[cfg(unix)]
                    OpenFileCap::Real(real) => {
                        real_files::call_real_file(heap, types, real, op, result_ty, args)
                    }
                }
            }

            // Network & Connection (9 ops)
            HostOpId::NetworkFake => network::network_fake(heap, result_ty, args[0].clone()),
            HostOpId::NetworkFakeScripted => {
                network::network_fake_scripted(heap, result_ty, &args[0])
            }
            HostOpId::NetworkAuthorizeRelayRaw => {
                let directive = args[1].as_text();
                if network::authorize_relay_directive(&args[0], directive) {
                    // Avoid retaining a second copy of potentially sensitive headers.
                    let digest: [u8; 32] = Sha256::digest(directive.as_bytes()).into();
                    if self.authorized_sse_relays.len()
                        >= mo_def::limits::MO_LIMIT_API_SSE_RELAY_APPROVALS as usize
                    {
                        return Ok(Value::Bool(self.authorized_sse_relays.contains(&digest)));
                    }
                    self.authorized_sse_relays.insert(digest);
                    Ok(Value::Bool(true))
                } else {
                    Ok(Value::Bool(false))
                }
            }
            HostOpId::NetworkConnectUnix => {
                network::connect_unix(self, heap, types, result_ty, args)
            }
            HostOpId::NetworkConnect
            | HostOpId::NetworkConnectSecure
            | HostOpId::NetworkAllowHosts
            | HostOpId::NetworkRecordedCalls
            | HostOpId::ConnectionSetTimeouts
            | HostOpId::ConnectionRecycle
            | HostOpId::ConnectionWebsocketKeyRaw
            | HostOpId::ConnectionWebsocketFrameRaw
            | HostOpId::ConnectionWebsocketStepRaw
            | HostOpId::ConnectionSend
            | HostOpId::ConnectionReceive => network::call_network(
                heap,
                types,
                &self.open_connections,
                op,
                result_ty,
                args,
                self.task_cancel.as_deref(),
            ),

            // Sqlite & Sqlite.Database (8 ops)
            HostOpId::SqliteFake => sqlite::sqlite_fake(heap, result_ty, args.first()),
            HostOpId::SqliteOpen
            | HostOpId::SqliteRun
            | HostOpId::SqliteQuery
            | HostOpId::SqliteExecuteRaw
            | HostOpId::SqliteExecBatch
            | HostOpId::SqliteStatsRaw
            | HostOpId::SqliteResetStatsRaw => sqlite::call_sqlite(
                heap,
                types,
                #[cfg(unix)]
                &mut self.resolver,
                #[cfg(unix)]
                self.sqlite_pool.as_ref(),
                &self.open_databases,
                op,
                result_ty,
                args,
            ),

            // Command & Command.Process (11 ops)
            HostOpId::CommandFake => command::command_fake(heap, result_ty, args[0].clone()),
            HostOpId::CommandRunRaw
            | HostOpId::CommandWithin
            | HostOpId::CommandAllowPrograms
            | HostOpId::CommandAllowLoopback
            | HostOpId::CommandWithEnv
            | HostOpId::CommandAllowWorkspacePathsRaw
            | HostOpId::CommandAllowReadPathRaw
            | HostOpId::CommandRunStdinRaw
            | HostOpId::CommandSpawnStdinRaw
            | HostOpId::CommandProcessWriteStdinRaw
            | HostOpId::CommandProcessCloseStdinRaw
            | HostOpId::CommandSpawnRaw
            | HostOpId::CommandProcessPid
            | HostOpId::CommandProcessAlive
            | HostOpId::CommandProcessKillRaw
            | HostOpId::CommandProcessWaitRaw
            | HostOpId::CommandProcessPollRaw => command::call_command(
                heap,
                types,
                #[cfg(unix)]
                &mut self.resolver,
                command::CommandCounters {
                    cancel: self.task_cancel.as_deref(),
                    open_folders: &self.open_folders,
                    open_processes: &self.open_processes,
                },
                op,
                result_ty,
                args,
            ),

            // Display & Display.Window (13 ops)
            HostOpId::DisplayOpenRaw
            | HostOpId::DisplayPresentRaw
            | HostOpId::DisplayPollEventsRaw
            | HostOpId::DisplaySize
            | HostOpId::DisplayScaleFactor
            | HostOpId::DisplaySetTitle
            | HostOpId::DisplaySetCursorRaw
            | HostOpId::DisplayMeasureTextRaw
            | HostOpId::DisplayClipboardGetRaw
            | HostOpId::DisplayClipboardSetRaw
            | HostOpId::DisplayClose
            | HostOpId::DisplayRenderPngRaw
            | HostOpId::DisplayFakeRaw
            | HostOpId::DisplayFileDialogRaw
            | HostOpId::DisplaySetMenuRaw
            | HostOpId::DisplayLoadFontRaw
            | HostOpId::DisplayFakeDialogsRaw => display::call_display(
                heap,
                types,
                &self.display_manager,
                &self.open_windows,
                op,
                result_ty,
                args,
            ),
        }
    }
}

fn console_input_error(_: io::Error) -> HostError {
    HostError::Internal {
        reason: "internal error: console input unavailable",
    }
}

fn console_output_error(_: io::Error) -> HostError {
    HostError::Bug {
        reason: "printing to an output that is gone",
        detail: None,
    }
}

fn read_console_line(
    input: &mut dyn BufRead,
    heap: &Heap,
    types: &TypeTable,
    result_ty: u32,
) -> Result<Value, HostError> {
    let mut raw = Vec::new();
    input
        .take(MO_LIMIT_VALUE_BYTES + 2)
        .read_until(b'\n', &mut raw)
        .map_err(console_input_error)?;
    if raw.is_empty() {
        return Ok(heap.make_option(types, result_ty, None)?);
    }
    if raw.last() == Some(&b'\n') {
        raw.pop();
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
    }
    let decoded = String::from_utf8_lossy(&raw).into_owned();
    if decoded.len() as u64 > MO_LIMIT_VALUE_BYTES {
        return Err(HostError::OutOfMemory {
            value_bytes_limit: true,
        });
    }
    let text = heap.alloc_text(decoded)?;
    Ok(heap.make_option(types, result_ty, Some(text))?)
}

fn read_console_bytes(
    input: &mut dyn BufRead,
    heap: &Heap,
    count: usize,
) -> Result<Value, HostError> {
    let mut scratch = mo_heap::ScratchGuard::new(heap.budget());
    scratch.charge(count)?;
    let mut bytes = vec![0; count];
    if count > 0 {
        loop {
            match input.read(&mut bytes) {
                Ok(read) => {
                    bytes.truncate(read);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(console_input_error(error)),
            }
        }
    }
    drop(scratch);
    Ok(heap.alloc_bytes(bytes)?)
}

fn write_line_atomic(writer: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
    let mut line = Vec::with_capacity(bytes.len() + 1);
    line.extend_from_slice(bytes);
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

fn find_text_type(types: &TypeTable) -> Option<u32> {
    types
        .items
        .iter()
        .position(|t| t.kind == TypeKind::Text)
        .map(|i| i as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mo_bytecode::{LayoutDef, LayoutKind, NO_INDEX, TypeCase, TypeDef, TypeField};
    use mo_def::limits::{
        MO_LIMIT_FILE_IO_BYTES, MO_LIMIT_OPEN_FILES, MO_LIMIT_OPEN_FOLDERS, MO_LIMIT_PATH_LINKS,
        MO_LIMIT_SECURE_RANDOM_BYTES, MO_TIME_MAX_US, MO_TIME_MIN_US,
    };
    use mo_heap::print::value_print;

    fn base_type(kind: TypeKind) -> TypeDef {
        TypeDef {
            kind,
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
        }
    }

    fn cap_type(cap: Capability) -> TypeDef {
        let mut t = base_type(TypeKind::Capability);
        t.capability = Some(cap);
        t
    }

    struct HostFixture {
        types: TypeTable,
        text: u32,
        list_text: u32,
        opt_text: u32,
        map_tt: u32,
        args_cap: u32,
        env_cap: u32,
        console_cap: u32,
        files_cap: u32,
        readfiles_cap: u32,
        file_cap: u32,
        clock_cap: u32,
        random_cap: u32,
        securerandom_cap: u32,
        sqlite_cap: u32,
        res_unit: u32,
        res_text: u32,
        res_bytes: u32,
        res_int: u32,
        res_list_text: u32,
        res_entries: u32,
        res_file: u32,
    }

    impl HostFixture {
        fn new() -> Self {
            let mut items = Vec::new();
            let mut layouts = Vec::new();
            let push = |items: &mut Vec<TypeDef>, t: TypeDef| -> u32 {
                let id = items.len() as u32;
                items.push(t);
                id
            };

            let unit = push(&mut items, base_type(TypeKind::Unit));
            let int = push(&mut items, base_type(TypeKind::Int));
            let text = push(&mut items, base_type(TypeKind::Text));
            let bytes = push(&mut items, base_type(TypeKind::Bytes));
            let mut list_text_def = base_type(TypeKind::List);
            list_text_def.parameters = vec![text];
            let list_text = push(&mut items, list_text_def);

            let mut opt_text_def = base_type(TypeKind::Choice);
            opt_text_def.name = Some("Option".into());
            opt_text_def.has_fields = true;
            opt_text_def.cases = vec![
                TypeCase {
                    name_idx: 0,
                    name: "None".into(),
                    fields: vec![],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 1,
                    name: "Some".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: None,
                        ty: text,
                    }],
                    unnamed: true,
                },
            ];
            let opt_text = push(&mut items, opt_text_def);

            let mut map_tt_def = base_type(TypeKind::Map);
            map_tt_def.parameters = vec![text, text];
            let map_tt = push(&mut items, map_tt_def);

            let args_cap = push(&mut items, cap_type(Capability::Args));
            let env_cap = push(&mut items, cap_type(Capability::Env));
            let console_cap = push(&mut items, cap_type(Capability::Console));
            let files_cap = push(&mut items, cap_type(Capability::Files));
            let readfiles_cap = push(&mut items, cap_type(Capability::ReadFiles));
            let file_cap = push(&mut items, cap_type(Capability::File));
            let clock_cap = push(&mut items, cap_type(Capability::Clock));
            let random_cap = push(&mut items, cap_type(Capability::Random));
            let securerandom_cap = push(&mut items, cap_type(Capability::SecureRandom));
            let sqlite_cap = push(&mut items, cap_type(Capability::Sqlite));

            let mut file_err_def = base_type(TypeKind::Choice);
            file_err_def.name = Some("FileError".into());
            file_err_def.has_fields = true;
            file_err_def.cases = vec![
                TypeCase {
                    name_idx: 0,
                    name: "NotFound".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("path".into()),
                        ty: text,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 1,
                    name: "NotAllowed".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("path".into()),
                        ty: text,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 2,
                    name: "NotText".into(),
                    fields: vec![TypeField {
                        name_idx: None,
                        name: Some("path".into()),
                        ty: text,
                    }],
                    unnamed: false,
                },
                TypeCase {
                    name_idx: 3,
                    name: "Failed".into(),
                    fields: vec![
                        TypeField {
                            name_idx: None,
                            name: Some("path".into()),
                            ty: text,
                        },
                        TypeField {
                            name_idx: None,
                            name: Some("reason".into()),
                            ty: text,
                        },
                    ],
                    unnamed: false,
                },
            ];
            let file_err = push(&mut items, file_err_def);
            layouts.push(LayoutDef {
                kind: LayoutKind::Case,
                ty: file_err,
                case_index: 3,
                function: NO_INDEX,
                fields: vec![text, text],
            });

            let mut entry_kind_def = base_type(TypeKind::Choice);
            entry_kind_def.name = Some("EntryKind".into());
            entry_kind_def.cases = ["File", "Folder", "Link", "Other"]
                .iter()
                .enumerate()
                .map(|(i, n)| TypeCase {
                    name_idx: i as u32,
                    name: (*n).into(),
                    fields: vec![],
                    unnamed: false,
                })
                .collect();
            let entry_kind = push(&mut items, entry_kind_def);

            let mut entry_def = base_type(TypeKind::Record);
            entry_def.name = Some("Entry".into());
            entry_def.fields = vec![
                TypeField {
                    name_idx: None,
                    name: Some("name".into()),
                    ty: text,
                },
                TypeField {
                    name_idx: None,
                    name: Some("kind".into()),
                    ty: entry_kind,
                },
            ];
            let entry = push(&mut items, entry_def);
            layouts.push(LayoutDef {
                kind: LayoutKind::Record,
                ty: entry,
                case_index: 0,
                function: NO_INDEX,
                fields: vec![text, entry_kind],
            });

            let mut list_entry_def = base_type(TypeKind::List);
            list_entry_def.parameters = vec![entry];
            let list_entry = push(&mut items, list_entry_def);

            let mut make_res = |ok_ty: u32| -> u32 {
                let mut r = base_type(TypeKind::Choice);
                r.name = Some("Result".into());
                r.has_fields = true;
                r.cases = vec![
                    TypeCase {
                        name_idx: 0,
                        name: "Ok".into(),
                        fields: vec![TypeField {
                            name_idx: None,
                            name: None,
                            ty: ok_ty,
                        }],
                        unnamed: true,
                    },
                    TypeCase {
                        name_idx: 1,
                        name: "Error".into(),
                        fields: vec![TypeField {
                            name_idx: None,
                            name: None,
                            ty: file_err,
                        }],
                        unnamed: true,
                    },
                ];
                let r_ty = push(&mut items, r);
                layouts.push(LayoutDef {
                    kind: LayoutKind::Case,
                    ty: r_ty,
                    case_index: 1,
                    function: NO_INDEX,
                    fields: vec![file_err],
                });
                r_ty
            };

            let res_unit = make_res(unit);
            let res_text = make_res(text);
            let res_bytes = make_res(bytes);
            let res_int = make_res(int);
            let res_list_text = make_res(list_text);
            let res_entries = make_res(list_entry);
            let res_file = make_res(file_cap);

            let types = TypeTable::finish(items, layouts).unwrap();
            Self {
                types,
                text,
                list_text,
                opt_text,
                map_tt,
                args_cap,
                env_cap,
                console_cap,
                files_cap,
                readfiles_cap,
                file_cap,
                clock_cap,
                random_cap,
                securerandom_cap,
                sqlite_cap,
                res_unit,
                res_text,
                res_bytes,
                res_int,
                res_list_text,
                res_entries,
                res_file,
            }
        }
    }

    #[test]
    fn relay_approval_is_specific_to_serialized_directive() {
        let types = TypeTable::finish(
            vec![
                cap_type(Capability::Network),
                base_type(TypeKind::Bool),
                base_type(TypeKind::Text),
            ],
            Vec::new(),
        )
        .unwrap();
        let heap = Heap::new(1024 * 1024);
        let mut ctx = HostContext::stdio(Vec::new(), Vec::new());
        let recorder = TraceRecorder::new(
            trace::TraceKind::Main,
            String::new(),
            [0; 32],
            0,
            vec![],
            vec![],
            None,
        );
        ctx.set_trace_recorder(recorder.clone());
        ctx.set_allowed_hosts(&["example.org:443".into()]).unwrap();
        let net = ctx.make_real_capability(&heap, &types, 0).unwrap();
        let directive = r#"{"method":"GET","url":"https://example.org/events","mode":"raw","headers":[["X-Test","blue"]],"body":"sample","idle_timeout_ms":2500,"token_event":"item","done_event":"end","done_data":"ok","error_event":"fail"}"#;
        let other = directive.replace("example.org", "example.net");
        for (raw, expected) in [(directive, true), (&other, false)] {
            let args = [net.clone(), heap.alloc_text(raw.into()).unwrap()];
            let result = ctx
                .call_typed(
                    &heap,
                    &types,
                    HostOpId::NetworkAuthorizeRelayRaw,
                    1,
                    &args,
                    &[0, 2],
                )
                .unwrap();
            assert!(matches!(result, Value::Bool(v) if v == expected));
            assert_eq!(ctx.is_sse_relay_authorized(raw), expected);
        }
        for (before, after) in [
            ("GET", "POST"),
            ("/events", "/updates"),
            ("raw", "openai_sse"),
            ("blue", "green"),
            ("sample", "message"),
            ("2500", "3000"),
            ("item", "token"),
            ("end", "done"),
            ("\"ok\"", "\"complete\""),
            ("fail", "error"),
        ] {
            assert!(!ctx.is_sse_relay_authorized(&directive.replace(before, after)));
        }
        assert!(!ctx.is_sse_relay_authorized(&format!(" {directive}")));
        let recording = recorder.finish(trace::TraceOutcome::Returned("0".into()), 0);
        assert_eq!(recording.events.len(), 2);
        for event in recording.events {
            let trace::TraceBoundaryEvent::HostOp {
                args_saved,
                args_display,
                ..
            } = event
            else {
                unreachable!();
            };
            assert!(args_saved[1].is_empty());
            assert_eq!(args_display[1], "<REDACTED>");
        }
        for i in 1..=mo_def::limits::MO_LIMIT_API_SSE_RELAY_APPROVALS {
            let raw = directive.replace("sample", &i.to_string());
            let args = [net.clone(), heap.alloc_text(raw.clone()).unwrap()];
            let expected = i < mo_def::limits::MO_LIMIT_API_SSE_RELAY_APPROVALS;
            let result = ctx
                .call_typed(
                    &heap,
                    &types,
                    HostOpId::NetworkAuthorizeRelayRaw,
                    1,
                    &args,
                    &[0, 2],
                )
                .unwrap();
            assert!(matches!(result, Value::Bool(v) if v == expected));
            assert_eq!(ctx.is_sse_relay_authorized(&raw), expected);
        }
        assert!(ctx.is_sse_relay_authorized(directive));
    }

    #[test]
    fn real_and_fake_args_env_console() {
        let fx = HostFixture::new();
        let heap = Heap::new(1024 * 1024);
        let mut ctx = HostContext::with_io(
            vec!["alpha".to_string(), "beta".to_string()],
            vec![("KEY".to_string(), "VAL".to_string())],
            io::Cursor::new(b"first\r\nsecond".to_vec()),
            Vec::new(),
            Vec::new(),
        );

        let args_cap = ctx
            .make_real_capability(&heap, &fx.types, fx.args_cap)
            .unwrap();
        let all = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ArgsList,
                fx.list_text,
                &[args_cap],
            )
            .unwrap();
        let elems: Vec<&str> = all.as_list().iter().map(Value::as_text).collect();
        assert_eq!(elems, vec!["alpha", "beta"]);

        let env_cap = ctx
            .make_real_capability(&heap, &fx.types, fx.env_cap)
            .unwrap();
        let k_hit = heap.alloc_text("KEY".into()).unwrap();
        let got = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::EnvGet,
                fx.opt_text,
                &[env_cap, k_hit],
            )
            .unwrap();
        assert_eq!(
            heap.extract_case_field(&fx.types, fx.opt_text, &got, 1, 0)
                .as_text(),
            "VAL"
        );

        let real_console = ctx
            .make_real_capability(&heap, &fx.types, fx.console_cap)
            .unwrap();
        let l1 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ConsoleReadLine,
                fx.opt_text,
                std::slice::from_ref(&real_console),
            )
            .unwrap();
        assert_eq!(
            heap.extract_case_field(&fx.types, fx.opt_text, &l1, 1, 0)
                .as_text(),
            "first"
        );
        let l2 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ConsoleReadLine,
                fx.opt_text,
                std::slice::from_ref(&real_console),
            )
            .unwrap();
        assert_eq!(
            heap.extract_case_field(&fx.types, fx.opt_text, &l2, 1, 0)
                .as_text(),
            "second"
        );
        let eof = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ConsoleReadLine,
                fx.opt_text,
                &[real_console],
            )
            .unwrap();
        assert_eq!(eof.as_tag(), 0);

        // Verify real Sqlite capability can be constructed under default cwd root.
        let real_sqlite = ctx
            .make_real_capability(&heap, &fx.types, fx.sqlite_cap)
            .expect("real Sqlite capability");
        assert_eq!(real_sqlite.as_capability().kind, Capability::Sqlite);
    }

    #[test]
    fn clock_random_and_secure_random_parity() {
        let fx = HostFixture::new();
        let heap = Heap::new(4 * 1024 * 1024);
        let mut ctx = HostContext::stdio(Vec::new(), Vec::new());

        // Fake Clock.fixed + alias advance + bounds.
        let fixed = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ClockFixed,
                fx.clock_cap,
                &[Value::Time(-1)],
            )
            .unwrap();
        let alias = fixed.clone();
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::ClockNow,
                0,
                std::slice::from_ref(&fixed),
            )
            .unwrap()
            .as_time(),
            -1
        );
        ctx.call(
            &heap,
            &fx.types,
            HostOpId::ClockSleep,
            0,
            &[fixed.clone(), Value::Duration(2_500_000)],
        )
        .unwrap();
        assert_eq!(
            ctx.call(&heap, &fx.types, HostOpId::ClockNow, 0, &[alias])
                .unwrap()
                .as_time(),
            2_499_999
        );
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::ClockSleep,
                0,
                &[fixed.clone(), Value::Duration(-1)],
            )
            .err(),
            Some(HostError::Bug {
                reason: "negative sleep duration",
                detail: None
            })
        );
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::ClockSleep,
                0,
                &[fixed.clone(), Value::Duration(MO_TIME_MAX_US)],
            )
            .err(),
            Some(HostError::Bug {
                reason: "time outside the years 1 to 9999",
                detail: None
            })
        );
        // Failed sleep must not mutate clock.
        assert_eq!(
            ctx.call(&heap, &fx.types, HostOpId::ClockNow, 0, &[fixed])
                .unwrap()
                .as_time(),
            2_499_999
        );

        // Real Clock.
        let real_clock = ctx
            .make_real_capability(&heap, &fx.types, fx.clock_cap)
            .unwrap();
        let now = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ClockNow,
                0,
                std::slice::from_ref(&real_clock),
            )
            .unwrap()
            .as_time();
        assert!((MO_TIME_MIN_US..=MO_TIME_MAX_US).contains(&now));
        ctx.call(
            &heap,
            &fx.types,
            HostOpId::ClockSleep,
            0,
            &[real_clock.clone(), Value::Duration(0)],
        )
        .unwrap();
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::ClockSleep,
                0,
                &[
                    real_clock,
                    Value::Duration(MO_TIME_MAX_US - MO_TIME_MIN_US + 1)
                ],
            )
            .err(),
            Some(HostError::Bug {
                reason: "time outside the years 1 to 9999",
                detail: None
            })
        );

        // Random.seeded(0).int(0, 100) == 60 (pinned by C test_host.c:920).
        let rng = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::RandomSeeded,
                fx.random_cap,
                &[Value::Int(0)],
            )
            .unwrap();
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::RandomInt,
                1,
                &[rng.clone(), Value::Int(0), Value::Int(100)],
            )
            .unwrap()
            .as_int(),
            60
        );
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::RandomInt,
                1,
                &[rng, Value::Int(5), Value::Int(5)],
            )
            .err(),
            Some(HostError::Bug {
                reason: "high not greater than low",
                detail: None
            })
        );

        // Real Random full range.
        let real_rng = ctx
            .make_real_capability(&heap, &fx.types, fx.random_cap)
            .unwrap();
        for _ in 0..32 {
            let v = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::RandomInt,
                    1,
                    &[real_rng.clone(), Value::Int(i64::MIN), Value::Int(i64::MAX)],
                )
                .unwrap()
                .as_int();
            assert!(v < i64::MAX);
        }

        // SecureRandom seeded determinism + bounds + real OS entropy.
        let sr1 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomSeeded,
                fx.securerandom_cap,
                &[Value::Int(42)],
            )
            .unwrap();
        let sr2 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomSeeded,
                fx.securerandom_cap,
                &[Value::Int(42)],
            )
            .unwrap();
        let b1 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomBytes,
                3,
                &[sr1.clone(), Value::Int(48)],
            )
            .unwrap();
        let b2 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomBytes,
                3,
                &[sr2, Value::Int(48)],
            )
            .unwrap();
        assert_eq!(b1.as_bytes(), b2.as_bytes());
        assert_eq!(b1.as_bytes().len(), 48);
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomBytes,
                3,
                &[sr1.clone(), Value::Int(-1)]
            )
            .err(),
            Some(HostError::Bug {
                reason: "count outside 0 to 65536",
                detail: None
            })
        );
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomBytes,
                3,
                &[sr1, Value::Int((MO_LIMIT_SECURE_RANDOM_BYTES + 1) as i64)],
            )
            .err(),
            Some(HostError::Bug {
                reason: "count outside 0 to 65536",
                detail: None
            })
        );

        let real_sr = ctx
            .make_real_capability(&heap, &fx.types, fx.securerandom_cap)
            .unwrap();
        let r1 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomBytes,
                3,
                &[real_sr.clone(), Value::Int(32)],
            )
            .unwrap();
        let r2 = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::SecurerandomBytes,
                3,
                &[real_sr, Value::Int(32)],
            )
            .unwrap();
        assert_ne!(r1.as_bytes(), r2.as_bytes());
    }

    #[test]
    fn fake_files_and_file_handles_parity() {
        let fx = HostFixture::new();
        let heap = Heap::new(16 * 1024 * 1024);
        let mut ctx = HostContext::stdio(Vec::new(), Vec::new());

        // Invalid keys rejected with exact bug reason and detail.
        for bad in ["/a", "", ".", "..", "./a", "../a", "a/", "a//b"] {
            let mut m = MoMap::new(fx.text, fx.text);
            m.set(
                &fx.types,
                &heap,
                heap.alloc_text(bad.into()).unwrap(),
                heap.alloc_text("x".into()).unwrap(),
            )
            .unwrap();
            let mv = heap.alloc_map(m).unwrap();
            assert_eq!(
                ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesInMemory,
                    fx.files_cap,
                    &[mv]
                )
                .err(),
                Some(HostError::Bug {
                    reason: "fake has a key that is not a plain relative path",
                    detail: Some(bad.to_string())
                })
            );
        }

        // File-and-folder collision.
        let mut m = MoMap::new(fx.text, fx.text);
        m.set(
            &fx.types,
            &heap,
            heap.alloc_text("a".into()).unwrap(),
            heap.alloc_text("x".into()).unwrap(),
        )
        .unwrap();
        m.set(
            &fx.types,
            &heap,
            heap.alloc_text("a/b".into()).unwrap(),
            heap.alloc_text("y".into()).unwrap(),
        )
        .unwrap();
        let mv = heap.alloc_map(m).unwrap();
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::FilesInMemory,
                fx.files_cap,
                &[mv]
            )
            .err(),
            Some(HostError::Bug {
                reason: "fake has a file that is also a folder",
                detail: Some("a".to_string())
            })
        );

        // Full fake binary file lifecycle + open file cap (64).
        let empty_map = heap.alloc_map(MoMap::new(fx.text, fx.text)).unwrap();
        let files = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesInMemory,
                fx.files_cap,
                &[empty_map],
            )
            .unwrap();
        let p = heap.alloc_text("db.bin".into()).unwrap();
        let res = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesOpen,
                fx.res_file,
                &[files.clone(), p],
            )
            .unwrap();
        assert_eq!(res.as_tag(), 0);
        let fh = heap.extract_case_field(&fx.types, fx.res_file, &res, 0, 0);
        assert_eq!(ctx.open_files(), 1);

        let payload = heap.alloc_bytes(vec![0xaa, 0xbb]).unwrap();
        ctx.call(
            &heap,
            &fx.types,
            HostOpId::FilesWriteAt,
            fx.res_unit,
            &[fh.clone(), Value::Int(4), payload],
        )
        .unwrap();
        let rd = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesReadAt,
                fx.res_bytes,
                &[fh.clone(), Value::Int(0), Value::Int(10)],
            )
            .unwrap();
        assert_eq!(
            heap.extract_case_field(&fx.types, fx.res_bytes, &rd, 0, 0)
                .as_bytes(),
            &[0, 0, 0, 0, 0xaa, 0xbb]
        );
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::FilesReadAt,
                fx.res_bytes,
                &[
                    fh.clone(),
                    Value::Int(0),
                    Value::Int((MO_LIMIT_FILE_IO_BYTES + 1) as i64)
                ],
            )
            .err(),
            Some(HostError::Bug {
                reason: "read count outside 0 to the read limit",
                detail: None
            })
        );
        drop(fh);
        drop(res);
        assert_eq!(ctx.open_files(), 0);

        // Enforce 64 open file handle limit on fake files too.
        let mut handles = Vec::new();
        for i in 0..MO_LIMIT_OPEN_FILES {
            let name = heap.alloc_text(format!("f{i}.bin")).unwrap();
            let r = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesOpen,
                    fx.res_file,
                    &[files.clone(), name],
                )
                .unwrap();
            handles.push(r);
        }
        let extra = heap.alloc_text("over.bin".into()).unwrap();
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::FilesOpen,
                fx.res_file,
                &[files.clone(), extra]
            )
            .err(),
            Some(HostError::Bug {
                reason: "too many files open at once",
                detail: None
            })
        );
        handles.clear();
        assert_eq!(ctx.open_files(), 0);
        let _ = fx.map_tt;
        let _ = fx.file_cap;
        let _ = fx.res_int;
        let _ = fx.res_entries;
        let _ = fx.res_list_text;
        let _ = fx.res_text;
        let _ = fx.readfiles_cap;
    }

    #[cfg(unix)]
    #[test]
    fn real_files_confinement_symlinks_and_limits() {
        use std::os::unix::fs::symlink;
        let fx = HostFixture::new();
        let heap = Heap::new(16 * 1024 * 1024);

        let base = std::env::temp_dir().join(format!(
            "mo-rust-host-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "topsecret").unwrap();
        std::fs::write(root.join("ok.txt"), "hello").unwrap();
        symlink("../outside/secret.txt", root.join("escape_rel")).unwrap();
        symlink("/etc/hosts", root.join("escape_abs")).unwrap();
        symlink("ok.txt", root.join("link_inside")).unwrap();
        for i in 0..=MO_LIMIT_PATH_LINKS {
            let target = if i == MO_LIMIT_PATH_LINKS {
                "ok.txt".to_string()
            } else {
                format!("l{}", i + 1)
            };
            symlink(target, root.join(format!("l{i}"))).unwrap();
        }

        for force_fallback in [false, true] {
            let mut ctx =
                HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&root)).unwrap();
            ctx.set_force_fallback(force_fallback);
            let files = ctx
                .make_real_capability(&heap, &fx.types, fx.files_cap)
                .unwrap();
            assert_eq!(ctx.open_folders(), 1);

            let call_str = |ctx: &mut HostContext, op: HostOpId, ty: u32, path: &str| -> String {
                let p = heap.alloc_text(path.into()).unwrap();
                let res = ctx
                    .call(&heap, &fx.types, op, ty, &[files.clone(), p])
                    .unwrap();
                value_print(&fx.types, ty, &res)
            };

            assert_eq!(
                call_str(&mut ctx, HostOpId::FilesReadText, fx.res_text, "ok.txt"),
                "Ok(\"hello\")"
            );
            assert_eq!(
                call_str(
                    &mut ctx,
                    HostOpId::FilesReadText,
                    fx.res_text,
                    "link_inside"
                ),
                "Ok(\"hello\")"
            );
            assert_eq!(
                call_str(
                    &mut ctx,
                    HostOpId::FilesReadText,
                    fx.res_text,
                    "../outside/secret.txt"
                ),
                "Error(NotAllowed(path: \"../outside/secret.txt\"))"
            );
            assert_eq!(
                call_str(&mut ctx, HostOpId::FilesReadText, fx.res_text, "escape_rel"),
                "Error(NotAllowed(path: \"escape_rel\"))"
            );
            assert_eq!(
                call_str(&mut ctx, HostOpId::FilesReadText, fx.res_text, "escape_abs"),
                "Error(NotAllowed(path: \"escape_abs\"))"
            );
            assert_eq!(
                call_str(&mut ctx, HostOpId::FilesReadText, fx.res_text, "l1"),
                "Ok(\"hello\")"
            );
            assert_eq!(
                call_str(&mut ctx, HostOpId::FilesReadText, fx.res_text, "l0"),
                "Error(Failed(path: \"l0\", reason: \"too many links\"))"
            );
            // Strict no-symlink check on Files.open (even for internal symlinks).
            assert_eq!(
                call_str(&mut ctx, HostOpId::FilesOpen, fx.res_file, "link_inside"),
                "Error(NotAllowed(path: \"link_inside\"))"
            );
            assert_eq!(
                call_str(&mut ctx, HostOpId::FilesOpen, fx.res_file, "escape_rel"),
                "Error(NotAllowed(path: \"escape_rel\"))"
            );

            // Open folder limit (256).
            let mut ro_handles = Vec::new();
            for _ in 0..(MO_LIMIT_OPEN_FOLDERS - 1) {
                let h = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesReadOnly,
                        fx.readfiles_cap,
                        std::slice::from_ref(&files),
                    )
                    .unwrap();
                ro_handles.push(h);
            }
            assert_eq!(ctx.open_folders(), MO_LIMIT_OPEN_FOLDERS as u32);
            assert_eq!(
                ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesReadOnly,
                    fx.readfiles_cap,
                    std::slice::from_ref(&files),
                )
                .err(),
                Some(HostError::Bug {
                    reason: "too many folders open at once",
                    detail: None
                })
            );
            ro_handles.clear();
            assert_eq!(ctx.open_folders(), 1);

            // Binary file handle write_at / read_at / size / truncate / sync / rename.
            let p_db = heap.alloc_text("test.modb".into()).unwrap();
            let opened = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesOpen,
                    fx.res_file,
                    &[files.clone(), p_db],
                )
                .unwrap();
            let fh = heap.extract_case_field(&fx.types, fx.res_file, &opened, 0, 0);
            let data = heap.alloc_bytes(vec![1, 2, 3, 4]).unwrap();
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::FilesWriteAt,
                fx.res_unit,
                &[fh.clone(), Value::Int(4), data],
            )
            .unwrap();
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::FilesSync,
                fx.res_unit,
                std::slice::from_ref(&fh),
            )
            .unwrap();
            let sz = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesSize,
                    fx.res_int,
                    std::slice::from_ref(&fh),
                )
                .unwrap();
            assert_eq!(
                heap.extract_case_field(&fx.types, fx.res_int, &sz, 0, 0)
                    .as_int(),
                8
            );
            let rd = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesReadAt,
                    fx.res_bytes,
                    &[fh.clone(), Value::Int(0), Value::Int(8)],
                )
                .unwrap();
            assert_eq!(
                heap.extract_case_field(&fx.types, fx.res_bytes, &rd, 0, 0)
                    .as_bytes(),
                &[0, 0, 0, 0, 1, 2, 3, 4]
            );
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::FilesTruncate,
                fx.res_unit,
                &[fh.clone(), Value::Int(6)],
            )
            .unwrap();
            drop(fh);
            drop(opened);
            assert_eq!(ctx.open_files(), 0);
            let p_old = heap.alloc_text("test.modb".into()).unwrap();
            let p_new = heap.alloc_text("renamed.modb".into()).unwrap();
            let ren = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesRename,
                    fx.res_unit,
                    &[files.clone(), p_old, p_new],
                )
                .unwrap();
            assert_eq!(value_print(&fx.types, fx.res_unit, &ren), "Ok(Unit)");
            let p_rm = heap.alloc_text("renamed.modb".into()).unwrap();
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::FilesRemove,
                fx.res_unit,
                &[files.clone(), p_rm],
            )
            .unwrap();
            drop(files);
            assert_eq!(ctx.open_folders(), 0);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fake_file_locks_and_readfiles_open() {
        let fx = HostFixture::new();
        let heap = Heap::new(16 * 1024 * 1024);
        let mut ctx = HostContext::with_io(Vec::new(), Vec::new(), &[][..], Vec::new(), Vec::new());

        let mut init_map = MoMap::new(fx.text, fx.text);
        init_map
            .set(
                &fx.types,
                &heap,
                heap.alloc_text("sub/data.bin".into()).unwrap(),
                heap.alloc_text("abcdef".into()).unwrap(),
            )
            .unwrap();
        let mv = heap.alloc_map(init_map).unwrap();
        let files = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesInMemory,
                fx.files_cap,
                &[mv],
            )
            .unwrap();
        let ro = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesReadOnly,
                fx.readfiles_cap,
                std::slice::from_ref(&files),
            )
            .unwrap();

        // ReadFiles.open error cases: missing (never creates), escape, folder.
        let p_missing = heap.alloc_text("missing.bin".into()).unwrap();
        let r_missing = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ReadfilesOpen,
                fx.res_file,
                &[ro.clone(), p_missing.clone()],
            )
            .unwrap();
        assert_eq!(
            value_print(&fx.types, fx.res_file, &r_missing),
            "Error(NotFound(path: \"missing.bin\"))"
        );
        let exists_missing = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ReadfilesExists,
                fx.text, // ignored for Bool
                &[ro.clone(), p_missing],
            )
            .unwrap();
        assert!(!exists_missing.as_bool());

        let p_escape = heap.alloc_text("../escape.bin".into()).unwrap();
        let r_escape = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ReadfilesOpen,
                fx.res_file,
                &[ro.clone(), p_escape],
            )
            .unwrap();
        assert_eq!(
            value_print(&fx.types, fx.res_file, &r_escape),
            "Error(NotAllowed(path: \"../escape.bin\"))"
        );

        let p_dir = heap.alloc_text("sub".into()).unwrap();
        let r_dir = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ReadfilesOpen,
                fx.res_file,
                &[ro.clone(), p_dir],
            )
            .unwrap();
        assert_eq!(
            value_print(&fx.types, fx.res_file, &r_dir),
            "Error(Failed(path: \"sub\", reason: \"is a folder\"))"
        );

        // Open one read-only handle and two writable handles to the same file.
        let p_data = heap.alloc_text("sub/data.bin".into()).unwrap();
        let ro_open = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::ReadfilesOpen,
                fx.res_file,
                &[ro.clone(), p_data.clone()],
            )
            .unwrap();
        assert_eq!(ro_open.as_tag(), 0);
        let ro_fh = heap.extract_case_field(&fx.types, fx.res_file, &ro_open, 0, 0);

        // Read-only handle allows read_at, size, lock_shared, unlock; refuses mutations & lock_exclusive.
        let sz = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesSize,
                fx.res_int,
                std::slice::from_ref(&ro_fh),
            )
            .unwrap();
        assert_eq!(value_print(&fx.types, fx.res_int, &sz), "Ok(6)");
        let rd = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesReadAt,
                fx.res_bytes,
                &[ro_fh.clone(), Value::Int(1), Value::Int(3)],
            )
            .unwrap();
        assert_eq!(
            heap.extract_case_field(&fx.types, fx.res_bytes, &rd, 0, 0)
                .as_bytes(),
            b"bcd"
        );
        let payload = heap.alloc_bytes(vec![1, 2]).unwrap();
        for (op, args) in [
            (
                HostOpId::FilesWriteAt,
                vec![ro_fh.clone(), Value::Int(0), payload],
            ),
            (HostOpId::FilesTruncate, vec![ro_fh.clone(), Value::Int(2)]),
            (HostOpId::FilesSync, vec![ro_fh.clone()]),
            (HostOpId::FilesLockExclusive, vec![ro_fh.clone()]),
        ] {
            let res = ctx.call(&heap, &fx.types, op, fx.res_unit, &args).unwrap();
            assert_eq!(
                value_print(&fx.types, fx.res_unit, &res),
                "Error(NotAllowed(path: \"sub/data.bin\"))",
                "op={op:?}"
            );
        }

        // Unlocking an unlocked handle succeeds.
        let un_idle = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesUnlock,
                fx.res_unit,
                std::slice::from_ref(&ro_fh),
            )
            .unwrap();
        assert_eq!(value_print(&fx.types, fx.res_unit, &un_idle), "Ok(Unit)");

        // Shared concurrency + exclusive conflict + upgrade + downgrade + drop auto-unlock.
        let rw1_open = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesOpen,
                fx.res_file,
                &[files.clone(), p_data.clone()],
            )
            .unwrap();
        let rw1 = heap.extract_case_field(&fx.types, fx.res_file, &rw1_open, 0, 0);
        let rw2_open = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesOpen,
                fx.res_file,
                &[files.clone(), p_data.clone()],
            )
            .unwrap();
        let rw2 = heap.extract_case_field(&fx.types, fx.res_file, &rw2_open, 0, 0);

        // Two handles can hold lock_shared concurrently.
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockShared,
                    fx.res_unit,
                    std::slice::from_ref(&ro_fh),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockShared,
                    fx.res_unit,
                    std::slice::from_ref(&rw1),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        // Exclusive fails while another handle holds shared.
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockExclusive,
                    fx.res_unit,
                    std::slice::from_ref(&rw1),
                )
                .unwrap()
            ),
            "Error(Failed(path: \"sub/data.bin\", reason: \"file is locked\"))"
        );
        // Dropping ro_fh releases its shared lock so rw1 can upgrade to exclusive!
        drop(ro_fh);
        drop(ro_open);
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockExclusive,
                    fx.res_unit,
                    std::slice::from_ref(&rw1),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        // Re-locking exclusive on same handle is idempotent.
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockExclusive,
                    fx.res_unit,
                    std::slice::from_ref(&rw1),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        // Another handle cannot acquire shared or exclusive while rw1 holds exclusive.
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockShared,
                    fx.res_unit,
                    std::slice::from_ref(&rw2),
                )
                .unwrap()
            ),
            "Error(Failed(path: \"sub/data.bin\", reason: \"file is locked exclusively\"))"
        );
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockExclusive,
                    fx.res_unit,
                    std::slice::from_ref(&rw2),
                )
                .unwrap()
            ),
            "Error(Failed(path: \"sub/data.bin\", reason: \"file is locked\"))"
        );
        // Downgrade rw1 exclusive -> shared lets rw2 also acquire shared.
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockShared,
                    fx.res_unit,
                    std::slice::from_ref(&rw1),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockShared,
                    fx.res_unit,
                    std::slice::from_ref(&rw2),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        // Unlock rw2, re-lock rw1 exclusive, then drop rw1 without unlock -> rw2 can lock exclusive.
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesUnlock,
                    fx.res_unit,
                    std::slice::from_ref(&rw2),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockExclusive,
                    fx.res_unit,
                    std::slice::from_ref(&rw1),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        drop(rw1);
        drop(rw1_open);
        assert_eq!(
            value_print(
                &fx.types,
                fx.res_unit,
                &ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesLockExclusive,
                    fx.res_unit,
                    std::slice::from_ref(&rw2),
                )
                .unwrap()
            ),
            "Ok(Unit)"
        );
        drop(rw2);
        drop(rw2_open);
        assert_eq!(ctx.open_files(), 0);

        // Enforce MO_LIMIT_OPEN_FILES on ReadFiles.open too.
        let mut ro_handles = Vec::new();
        for _ in 0..MO_LIMIT_OPEN_FILES {
            let r = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::ReadfilesOpen,
                    fx.res_file,
                    &[ro.clone(), p_data.clone()],
                )
                .unwrap();
            ro_handles.push(r);
        }
        assert_eq!(
            ctx.call(
                &heap,
                &fx.types,
                HostOpId::ReadfilesOpen,
                fx.res_file,
                &[ro, p_data],
            )
            .err(),
            Some(HostError::Bug {
                reason: "too many files open at once",
                detail: None
            })
        );
        ro_handles.clear();
        assert_eq!(ctx.open_files(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn real_readfiles_open_and_attenuation() {
        use std::os::unix::fs::symlink;
        let fx = HostFixture::new();
        let heap = Heap::new(16 * 1024 * 1024);

        let base = std::env::temp_dir().join(format!(
            "mo-rust-ro-open-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.bin"), b"secret").unwrap();
        std::fs::write(root.join("data.bin"), b"0123456789").unwrap();
        symlink("../outside/secret.bin", root.join("escape_rel")).unwrap();
        symlink("/etc/hosts", root.join("escape_abs")).unwrap();

        for force_fallback in [false, true] {
            let mut ctx =
                HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&root)).unwrap();
            ctx.set_force_fallback(force_fallback);
            let ro = ctx
                .make_real_capability(&heap, &fx.types, fx.readfiles_cap)
                .unwrap();

            let open_str = |ctx: &mut HostContext, path: &str| -> String {
                let p = heap.alloc_text(path.into()).unwrap();
                let res = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::ReadfilesOpen,
                        fx.res_file,
                        &[ro.clone(), p],
                    )
                    .unwrap();
                value_print(&fx.types, fx.res_file, &res)
            };

            assert_eq!(
                open_str(&mut ctx, "missing.bin"),
                "Error(NotFound(path: \"missing.bin\"))"
            );
            assert!(!root.join("missing.bin").exists());
            assert_eq!(
                open_str(&mut ctx, "../outside/secret.bin"),
                "Error(NotAllowed(path: \"../outside/secret.bin\"))"
            );
            assert_eq!(
                open_str(&mut ctx, "escape_rel"),
                "Error(NotAllowed(path: \"escape_rel\"))"
            );
            assert_eq!(
                open_str(&mut ctx, "escape_abs"),
                "Error(NotAllowed(path: \"escape_abs\"))"
            );
            assert_eq!(
                open_str(&mut ctx, "dir"),
                "Error(Failed(path: \"dir\", reason: \"is a folder\"))"
            );

            let p_ok = heap.alloc_text("data.bin".into()).unwrap();
            let opened = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::ReadfilesOpen,
                    fx.res_file,
                    &[ro.clone(), p_ok.clone()],
                )
                .unwrap();
            assert_eq!(opened.as_tag(), 0);
            let fh = heap.extract_case_field(&fx.types, fx.res_file, &opened, 0, 0);
            assert_eq!(ctx.open_files(), 1);

            // Allowed operations: size, read_at, lock_shared, unlock.
            let sz = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesSize,
                    fx.res_int,
                    std::slice::from_ref(&fh),
                )
                .unwrap();
            assert_eq!(value_print(&fx.types, fx.res_int, &sz), "Ok(10)");
            let rd = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesReadAt,
                    fx.res_bytes,
                    &[fh.clone(), Value::Int(2), Value::Int(4)],
                )
                .unwrap();
            assert_eq!(
                heap.extract_case_field(&fx.types, fx.res_bytes, &rd, 0, 0)
                    .as_bytes(),
                b"2345"
            );
            assert_eq!(
                value_print(
                    &fx.types,
                    fx.res_unit,
                    &ctx.call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesLockShared,
                        fx.res_unit,
                        std::slice::from_ref(&fh),
                    )
                    .unwrap()
                ),
                "Ok(Unit)"
            );
            assert_eq!(
                value_print(
                    &fx.types,
                    fx.res_unit,
                    &ctx.call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesUnlock,
                        fx.res_unit,
                        std::slice::from_ref(&fh),
                    )
                    .unwrap()
                ),
                "Ok(Unit)"
            );
            // Unlocking an already-unlocked handle succeeds.
            assert_eq!(
                value_print(
                    &fx.types,
                    fx.res_unit,
                    &ctx.call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesUnlock,
                        fx.res_unit,
                        std::slice::from_ref(&fh),
                    )
                    .unwrap()
                ),
                "Ok(Unit)"
            );

            // Refused operations: write_at, truncate, sync, lock_exclusive.
            let bytes = heap.alloc_bytes(b"XXXX".to_vec()).unwrap();
            for (op, args) in [
                (
                    HostOpId::FilesWriteAt,
                    vec![fh.clone(), Value::Int(0), bytes],
                ),
                (HostOpId::FilesTruncate, vec![fh.clone(), Value::Int(1)]),
                (HostOpId::FilesSync, vec![fh.clone()]),
                (HostOpId::FilesLockExclusive, vec![fh.clone()]),
            ] {
                let res = ctx.call(&heap, &fx.types, op, fx.res_unit, &args).unwrap();
                assert_eq!(
                    value_print(&fx.types, fx.res_unit, &res),
                    "Error(NotAllowed(path: \"data.bin\"))",
                    "fallback={force_fallback} op={op:?}"
                );
            }
            assert_eq!(std::fs::read(root.join("data.bin")).unwrap(), b"0123456789");
            drop(fh);
            drop(opened);
            assert_eq!(ctx.open_files(), 0);

            // Open file handle limit enforced.
            let mut handles = Vec::new();
            for _ in 0..MO_LIMIT_OPEN_FILES {
                let r = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::ReadfilesOpen,
                        fx.res_file,
                        &[ro.clone(), p_ok.clone()],
                    )
                    .unwrap();
                handles.push(r);
            }
            assert_eq!(
                ctx.call(
                    &heap,
                    &fx.types,
                    HostOpId::ReadfilesOpen,
                    fx.res_file,
                    &[ro.clone(), p_ok],
                )
                .err(),
                Some(HostError::Bug {
                    reason: "too many files open at once",
                    detail: None
                })
            );
            handles.clear();
            assert_eq!(ctx.open_files(), 0);
            drop(ro);
            assert_eq!(ctx.open_folders(), 0);
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn real_flock_multithreaded_and_drop_release() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};
        use std::thread;

        let base = std::env::temp_dir().join(format!(
            "mo-rust-flock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("counter.bin"), 0u64.to_be_bytes()).unwrap();

        const THREADS: usize = 8;
        const ITERS: usize = 25;

        // 1. 8-thread exclusive lock contention: strict mutual exclusion + lost-update-free RMW.
        let start_barrier = Arc::new(Barrier::new(THREADS));
        let active_writers = Arc::new(AtomicUsize::new(0));
        let max_writers = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let dir = base.clone();
            let barrier = Arc::clone(&start_barrier);
            let active = Arc::clone(&active_writers);
            let max_seen = Arc::clone(&max_writers);
            handles.push(thread::spawn(move || {
                let fx = HostFixture::new();
                let heap = Heap::new(8 * 1024 * 1024);
                let mut ctx =
                    HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&dir)).unwrap();
                let files = ctx
                    .make_real_capability(&heap, &fx.types, fx.files_cap)
                    .unwrap();
                let p = heap.alloc_text("counter.bin".into()).unwrap();
                let opened = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesOpen,
                        fx.res_file,
                        &[files, p],
                    )
                    .unwrap();
                let fh = heap.extract_case_field(&fx.types, fx.res_file, &opened, 0, 0);

                barrier.wait();
                for _ in 0..ITERS {
                    let lk = ctx
                        .call(
                            &heap,
                            &fx.types,
                            HostOpId::FilesLockExclusive,
                            fx.res_unit,
                            std::slice::from_ref(&fh),
                        )
                        .unwrap();
                    assert_eq!(lk.as_tag(), 0);
                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(cur, Ordering::SeqCst);
                    assert_eq!(cur, 1, "exclusive lock violated mutual exclusion");

                    let rd = ctx
                        .call(
                            &heap,
                            &fx.types,
                            HostOpId::FilesReadAt,
                            fx.res_bytes,
                            &[fh.clone(), Value::Int(0), Value::Int(8)],
                        )
                        .unwrap();
                    let raw = heap.extract_case_field(&fx.types, fx.res_bytes, &rd, 0, 0);
                    let val = u64::from_be_bytes(raw.as_bytes().try_into().unwrap());
                    thread::yield_now();
                    let next = heap.alloc_bytes((val + 1).to_be_bytes().to_vec()).unwrap();
                    let wr = ctx
                        .call(
                            &heap,
                            &fx.types,
                            HostOpId::FilesWriteAt,
                            fx.res_unit,
                            &[fh.clone(), Value::Int(0), next],
                        )
                        .unwrap();
                    assert_eq!(wr.as_tag(), 0);

                    active.fetch_sub(1, Ordering::SeqCst);
                    let un = ctx
                        .call(
                            &heap,
                            &fx.types,
                            HostOpId::FilesUnlock,
                            fx.res_unit,
                            std::slice::from_ref(&fh),
                        )
                        .unwrap();
                    assert_eq!(un.as_tag(), 0);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_writers.load(Ordering::SeqCst), 1);
        let final_bytes = std::fs::read(base.join("counter.bin")).unwrap();
        let final_count = u64::from_be_bytes(final_bytes.as_slice().try_into().unwrap());
        assert_eq!(final_count, (THREADS * ITERS) as u64);

        // 2. 8-thread concurrent lock_shared readers via ReadFiles.open:
        //    All 8 threads hold lock_shared simultaneously and meet at a barrier before unlocking.
        let shared_barrier = Arc::new(Barrier::new(THREADS));
        let mut reader_handles = Vec::with_capacity(THREADS);
        for _ in 0..THREADS {
            let dir = base.clone();
            let barrier = Arc::clone(&shared_barrier);
            reader_handles.push(thread::spawn(move || {
                let fx = HostFixture::new();
                let heap = Heap::new(8 * 1024 * 1024);
                let mut ctx =
                    HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&dir)).unwrap();
                let ro = ctx
                    .make_real_capability(&heap, &fx.types, fx.readfiles_cap)
                    .unwrap();
                let p = heap.alloc_text("counter.bin".into()).unwrap();
                let opened = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::ReadfilesOpen,
                        fx.res_file,
                        &[ro, p],
                    )
                    .unwrap();
                let fh = heap.extract_case_field(&fx.types, fx.res_file, &opened, 0, 0);

                let lk = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesLockShared,
                        fx.res_unit,
                        std::slice::from_ref(&fh),
                    )
                    .unwrap();
                assert_eq!(lk.as_tag(), 0);
                // If lock_shared were exclusive, this barrier would deadlock.
                barrier.wait();
                let rd = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesReadAt,
                        fx.res_bytes,
                        &[fh.clone(), Value::Int(0), Value::Int(8)],
                    )
                    .unwrap();
                let raw = heap.extract_case_field(&fx.types, fx.res_bytes, &rd, 0, 0);
                assert_eq!(
                    u64::from_be_bytes(raw.as_bytes().try_into().unwrap()),
                    (THREADS * ITERS) as u64
                );
                let un = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesUnlock,
                        fx.res_unit,
                        std::slice::from_ref(&fh),
                    )
                    .unwrap();
                assert_eq!(un.as_tag(), 0);
            }));
        }
        for h in reader_handles {
            h.join().unwrap();
        }

        // 3. Automatic lock release when RealOpenFile drops without explicit unlock.
        let fx = HostFixture::new();
        let heap = Heap::new(8 * 1024 * 1024);
        let mut ctx = HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&base)).unwrap();
        let files = ctx
            .make_real_capability(&heap, &fx.types, fx.files_cap)
            .unwrap();
        let p = heap.alloc_text("counter.bin".into()).unwrap();
        let opened = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesOpen,
                fx.res_file,
                &[files.clone(), p.clone()],
            )
            .unwrap();
        let fh = heap.extract_case_field(&fx.types, fx.res_file, &opened, 0, 0);
        let lk = ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesLockExclusive,
                fx.res_unit,
                std::slice::from_ref(&fh),
            )
            .unwrap();
        assert_eq!(lk.as_tag(), 0);

        // Verify another open file description cannot acquire a non-blocking flock while fh lives.
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(base.join("counter.bin"))
            .unwrap();
        assert_eq!(
            rustix::fs::flock(&probe, rustix::fs::FlockOperation::NonBlockingLockExclusive),
            Err(rustix::io::Errno::WOULDBLOCK)
        );
        // Drop fh without calling unlock -> OwnedFd closes -> flock releases immediately.
        drop(fh);
        drop(opened);
        assert_eq!(ctx.open_files(), 0);
        assert_eq!(
            rustix::fs::flock(&probe, rustix::fs::FlockOperation::NonBlockingLockExclusive),
            Ok(())
        );
        let _ = rustix::fs::flock(&probe, rustix::fs::FlockOperation::Unlock);
        drop(probe);
        drop(files);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn fake_and_real_files_match_on_nul_paths_and_rename_precedence() {
        let base =
            std::env::temp_dir().join(format!("mo_host_nul_rename_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let fx = HostFixture::new();
        let heap = Heap::new(8 * 1024 * 1024);
        let mut fake_ctx = HostContext::stdio(Vec::new(), Vec::new());
        let mut real_ctx =
            HostContext::stdio_with_root(Vec::new(), Vec::new(), Some(&base)).unwrap();

        let fake_files = fake_ctx
            .restore_fake_capability(
                &heap,
                fx.files_cap,
                FakeCapInit::Files {
                    files: Vec::new(),
                    folders: Vec::new(),
                },
            )
            .unwrap();
        let real_files = real_ctx
            .make_real_capability(&heap, &fx.types, fx.files_cap)
            .unwrap();

        // 1. Embedded NUL byte in path must return Error(NotAllowed) on both FakeFiles and RealFiles.
        let nul_path = heap.alloc_text("a\0b".into()).unwrap();
        let hello = heap.alloc_text("hello".into()).unwrap();
        let fake_write = fake_ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesWriteText,
                fx.res_unit,
                &[fake_files.clone(), nul_path.clone(), hello.clone()],
            )
            .unwrap();
        let real_write = real_ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesWriteText,
                fx.res_unit,
                &[real_files.clone(), nul_path.clone(), hello],
            )
            .unwrap();
        assert_eq!(
            mo_heap::print::value_print(&fx.types, fx.res_unit, &fake_write),
            "Error(NotAllowed(path: \"a\\u{0}b\"))"
        );
        assert_eq!(
            mo_heap::print::value_print(&fx.types, fx.res_unit, &real_write),
            "Error(NotAllowed(path: \"a\\u{0}b\"))"
        );

        // Files.in_memory must reject NUL bytes in initial keys as a bug.
        let mut map = MoMap::new(fx.text, fx.text);
        map.set(
            &fx.types,
            &heap,
            nul_path,
            heap.alloc_text("x".into()).unwrap(),
        )
        .unwrap();
        let map_val = heap.alloc_map(map).unwrap();
        let init_res = fake_ctx.call(
            &heap,
            &fx.types,
            HostOpId::FilesInMemory,
            fx.files_cap,
            &[map_val],
        );
        assert!(matches!(init_res, Err(HostError::Bug { .. })));

        for (ctx, cap) in [(&mut fake_ctx, &fake_files), (&mut real_ctx, &real_files)] {
            let folder = |path: &str| heap.alloc_text(path.into()).unwrap();
            let invalid = folder("dest\0ination");
            let narrowed = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesWithin,
                    fx.files_cap,
                    &[cap.clone(), folder("invalid\0root")],
                )
                .unwrap();
            let file = folder("file");
            let wrote = ctx
                .call(
                    &heap,
                    &fx.types,
                    HostOpId::FilesWriteText,
                    fx.res_unit,
                    &[cap.clone(), file.clone(), folder("data")],
                )
                .unwrap();
            assert_eq!(
                mo_heap::print::value_print(&fx.types, fx.res_unit, &wrote),
                "Ok(Unit)"
            );
            for (cap, from, to, expected) in [
                (
                    cap,
                    folder("missing"),
                    invalid.clone(),
                    "Error(NotAllowed(path: \"dest\\u{0}ination\"))",
                ),
                (
                    &narrowed,
                    file.clone(),
                    invalid,
                    "Error(NotAllowed(path: \"dest\\u{0}ination\"))",
                ),
                (
                    cap,
                    file,
                    folder("."),
                    "Error(Failed(path: \".\", reason: \"is a folder\"))",
                ),
                (
                    cap,
                    folder("file/child"),
                    folder("."),
                    "Error(Failed(path: \"file/child\", reason: \"not a folder\"))",
                ),
            ] {
                let result = ctx
                    .call(
                        &heap,
                        &fx.types,
                        HostOpId::FilesRename,
                        fx.res_unit,
                        &[cap.clone(), from, to],
                    )
                    .unwrap();
                assert_eq!(
                    mo_heap::print::value_print(&fx.types, fx.res_unit, &result),
                    expected
                );
            }
        }

        // 2. rename("missing", ".") must return Error(NotFound(path: "missing")) on both backends.
        let missing = heap.alloc_text("missing".into()).unwrap();
        let dot = heap.alloc_text(".".into()).unwrap();
        let fake_ren = fake_ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesRename,
                fx.res_unit,
                &[fake_files, missing.clone(), dot.clone()],
            )
            .unwrap();
        let real_ren = real_ctx
            .call(
                &heap,
                &fx.types,
                HostOpId::FilesRename,
                fx.res_unit,
                &[real_files, missing, dot],
            )
            .unwrap();
        assert_eq!(
            mo_heap::print::value_print(&fx.types, fx.res_unit, &fake_ren),
            "Error(NotFound(path: \"missing\"))"
        );
        assert_eq!(
            mo_heap::print::value_print(&fx.types, fx.res_unit, &real_ren),
            "Error(NotFound(path: \"missing\"))"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restored_fake_files_reject_nul_in_files_and_folders() {
        let fx = HostFixture::new();
        let heap = Heap::new(8 * 1024 * 1024);
        let mut ctx = HostContext::stdio(Vec::new(), Vec::new());
        let path = "a\0b";
        for (files, folders) in [
            (vec![(path.into(), vec![])], vec![]),
            (vec![], vec![path.into()]),
        ] {
            for (ty, init) in [
                (
                    fx.files_cap,
                    FakeCapInit::Files {
                        files: files.clone(),
                        folders: folders.clone(),
                    },
                ),
                (fx.readfiles_cap, FakeCapInit::ReadFiles { files, folders }),
            ] {
                assert!(matches!(
                    ctx.restore_fake_capability(&heap, ty, init),
                    Err(HostError::Bug {
                        detail: Some(detail),
                        ..
                    }) if detail == path
                ));
            }
        }
    }
}
