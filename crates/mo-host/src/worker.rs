use std::cell::RefCell;
#[cfg(unix)]
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use mo_bytecode::Capability;
use mo_bytecode::types::TypeTable;
use mo_heap::{Heap, Value};

use super::{
    ArgsState, ConsoleState, EnvState, FakeConsoleState, HandleCounter, HostContext, HostError,
    clock_random, command, fake_files, http_server, network, sqlite,
};

pub struct WorkerHost {
    #[cfg(unix)]
    root: Option<OwnedFd>,
    #[cfg(unix)]
    state: Option<OwnedFd>,
    #[cfg(unix)]
    force_fallback: bool,
    allowed_hosts: Option<Vec<network::TargetRule>>,
    read_only: bool,
    protect_service_stores: bool,
    terminal_input: bool,
    folders: Arc<HandleCounter>,
    files: Arc<HandleCounter>,
    connections: Arc<HandleCounter>,
    net_pools: Arc<network::ConnectionPoolRegistry>,
    databases: Arc<HandleCounter>,
    processes: Arc<HandleCounter>,
    http_listeners: Arc<HandleCounter>,
    http_connections: Arc<HandleCounter>,
}

enum Seed {
    Args(Vec<String>),
    Env(Vec<(String, String)>),
    Console,
    Clock(Instant),
    Network(Option<Vec<network::TargetRule>>),
    HttpServer(http_server::WorkerHttpServer),
    SecureRandom,
    #[cfg(unix)]
    Folder(Capability, OwnedFd, bool),
    #[cfg(unix)]
    OpenFile(super::real_files::WorkerOpenFile),
    #[cfg(unix)]
    Sqlite((OwnedFd, bool)),
    #[cfg(unix)]
    Command(super::command::WorkerCommand),
}

pub struct WorkerCapability {
    ty: u32,
    seed: Seed,
}

enum ProcessCapSeed {
    Real(WorkerCapability),
    Replay(Capability, u64),
    Chaos {
        kind: Capability,
        inner: Box<ProcessCapability>,
        state: Rc<RefCell<super::chaos::ChaosRngState>>,
    },
    FakeConsole(Rc<RefCell<FakeConsoleState>>),
    FakeClock(clock_random::SharedFakeClock),
    FakeSecureRandom(clock_random::SharedFakeSecureRandom),
    FakeFolder(fake_files::SharedFakeFolder),
    FakeNetwork(network::SharedFakeNetwork),
    FakeSqlite(sqlite::SharedFakeSqlite),
    FakeCommand(command::FakeCommandCap),
    LocalRealConsole,
    FakeHttpServer(http_server::WorkerHttpServer),
}

pub struct ProcessCapability {
    ty: u32,
    seed: ProcessCapSeed,
}

impl HostContext {
    #[must_use]
    pub fn capability_snapshot_bytes(&self, value: &Value) -> usize {
        let cap = value.as_capability();
        match cap.kind {
            Capability::Args => cap.inner.downcast_ref::<ArgsState>().map_or(0, |args| {
                args.list.as_list().iter().fold(0usize, |acc, v| {
                    acc.saturating_add(24).saturating_add(v.as_text().len())
                })
            }),
            Capability::Env => cap.inner.downcast_ref::<EnvState>().map_or(0, |env| {
                env.map.as_map().iter().fold(0usize, |acc, (k, v)| {
                    acc.saturating_add(48)
                        .saturating_add(k.as_text().len())
                        .saturating_add(v.as_text().len())
                })
            }),
            _ => 0,
        }
    }

    pub fn fork_worker_host(&self) -> Option<WorkerHost> {
        #[cfg(unix)]
        let duplicate = |fd: &Option<OwnedFd>| match fd {
            Some(fd) => rustix::io::fcntl_dupfd_cloexec(fd, 0).ok().map(Some),
            None => Some(None),
        };
        Some(WorkerHost {
            #[cfg(unix)]
            root: duplicate(&self.root_fd)?,
            #[cfg(unix)]
            state: duplicate(&self.state_fd)?,
            #[cfg(unix)]
            force_fallback: self.resolver.force_fallback,
            allowed_hosts: self.allowed_hosts.clone(),
            read_only: self.read_only_sandbox,
            protect_service_stores: self.protect_service_stores,
            terminal_input: self.terminal_input,
            folders: Arc::clone(&self.open_folders),
            files: Arc::clone(&self.open_files),
            connections: Arc::clone(&self.open_connections),
            net_pools: Arc::clone(&self.net_pools),
            databases: Arc::clone(&self.open_databases),
            processes: Arc::clone(&self.open_processes),
            http_listeners: Arc::clone(&self.open_http_listeners),
            http_connections: Arc::clone(&self.open_http_connections),
        })
    }

    pub fn fork_worker_capability(&mut self, value: &Value) -> Option<WorkerCapability> {
        let cap = value.as_capability();
        let seed = match cap.kind {
            Capability::Args => {
                let args = cap.inner.downcast_ref::<ArgsState>()?;
                Seed::Args(
                    args.list
                        .as_list()
                        .iter()
                        .map(|value| value.as_text().to_owned())
                        .collect(),
                )
            }
            Capability::Env => {
                let env = cap.inner.downcast_ref::<EnvState>()?;
                Seed::Env(
                    env.map
                        .as_map()
                        .iter()
                        .map(|(key, value)| (key.as_text().to_owned(), value.as_text().to_owned()))
                        .collect(),
                )
            }
            Capability::Console => match cap.inner.downcast_ref::<ConsoleState>()? {
                ConsoleState::Real if !self.custom_io => Seed::Console,
                ConsoleState::Real | ConsoleState::Fake(_) => return None,
            },
            Capability::Clock => Seed::Clock(clock_random::clock_worker_start(value)?),
            Capability::Network => Seed::Network(network::worker_allowed_hosts(value)?),
            Capability::HttpServer => {
                Seed::HttpServer(http_server::fork_worker_http_server(value)?)
            }
            Capability::SecureRandom if clock_random::secure_random_worker(value) => {
                Seed::SecureRandom
            }
            #[cfg(unix)]
            Capability::Files | Capability::ReadFiles => {
                let super::FolderCap::Real(folder) =
                    cap.inner.downcast_ref::<super::FolderCap>()?
                else {
                    return None;
                };
                Seed::Folder(
                    cap.kind,
                    super::real_files::resolve_folder_root(&mut self.resolver, folder).ok()?,
                    super::real_files::protects_service_stores(folder),
                )
            }
            #[cfg(unix)]
            Capability::File => Seed::OpenFile(super::real_files::fork_open_file(value)?),
            #[cfg(unix)]
            Capability::Sqlite => Seed::Sqlite(super::sqlite::worker_root(value)?),
            #[cfg(unix)]
            Capability::Command => Seed::Command(super::command::worker_seed(value)?),
            _ => return None,
        };
        Some(WorkerCapability {
            ty: cap.type_idx,
            seed,
        })
    }

    pub fn fork_process_capability(&mut self, value: &Value) -> Option<ProcessCapability> {
        let cap = value.as_capability();
        if let Some(replay) = cap.inner.downcast_ref::<super::ReplayHandleCap>() {
            return Some(ProcessCapability {
                ty: cap.type_idx,
                seed: ProcessCapSeed::Replay(cap.kind, replay.id),
            });
        }
        if let Some(wrapped) = cap.inner.downcast_ref::<super::chaos::ChaosCap>() {
            let inner = Box::new(self.fork_process_capability(&wrapped.inner)?);
            return Some(ProcessCapability {
                ty: cap.type_idx,
                seed: ProcessCapSeed::Chaos {
                    kind: cap.kind,
                    inner,
                    state: Rc::clone(&wrapped.state),
                },
            });
        }
        if cap.kind != Capability::File
            && let Some(real) = self.fork_worker_capability(value)
        {
            return Some(ProcessCapability {
                ty: cap.type_idx,
                seed: ProcessCapSeed::Real(real),
            });
        }
        let seed = match cap.kind {
            Capability::Console => match cap.inner.downcast_ref::<ConsoleState>()? {
                ConsoleState::Fake(fake) => ProcessCapSeed::FakeConsole(Rc::clone(fake)),
                ConsoleState::Real => ProcessCapSeed::LocalRealConsole,
            },
            Capability::HttpServer => {
                ProcessCapSeed::FakeHttpServer(http_server::fork_fake_http_server(value)?)
            }
            Capability::Clock => ProcessCapSeed::FakeClock(clock_random::fork_fake_clock(value)?),
            Capability::SecureRandom => {
                ProcessCapSeed::FakeSecureRandom(clock_random::fork_fake_secure_random(value)?)
            }
            Capability::Files | Capability::ReadFiles => {
                ProcessCapSeed::FakeFolder(fake_files::fork_fake_folder(value)?)
            }
            Capability::Network => ProcessCapSeed::FakeNetwork(network::fork_fake_network(value)?),
            Capability::Sqlite => ProcessCapSeed::FakeSqlite(sqlite::fork_fake_sqlite(value)?),
            Capability::Command => ProcessCapSeed::FakeCommand(command::fork_fake_command(value)?),
            _ => return None,
        };
        Some(ProcessCapability {
            ty: cap.type_idx,
            seed,
        })
    }
}

impl ProcessCapability {
    pub fn try_into_worker(self) -> Result<WorkerCapability, Box<Self>> {
        match self.seed {
            ProcessCapSeed::Real(worker) => Ok(worker),
            other => Err(Box::new(Self {
                ty: self.ty,
                seed: other,
            })),
        }
    }

    pub fn restore(
        &self,
        host: &mut HostContext,
        heap: &Heap,
        types: &TypeTable,
    ) -> Result<Value, HostError> {
        match &self.seed {
            ProcessCapSeed::Real(real) => real.restore(host, heap, types),
            ProcessCapSeed::Replay(kind, id) => Ok(heap.alloc_capability(
                *kind,
                self.ty,
                Rc::new(super::ReplayHandleCap { id: *id }),
            )?),
            ProcessCapSeed::Chaos { kind, inner, state } => {
                let restored = inner.restore(host, heap, types)?;
                Ok(heap.alloc_capability(
                    *kind,
                    self.ty,
                    Rc::new(super::chaos::ChaosCap {
                        inner: restored,
                        state: Rc::clone(state),
                    }),
                )?)
            }
            ProcessCapSeed::FakeConsole(fake) => Ok(heap.alloc_capability(
                Capability::Console,
                self.ty,
                Rc::new(ConsoleState::Fake(Rc::clone(fake))),
            )?),
            ProcessCapSeed::FakeClock(shared) => {
                clock_random::restore_fake_clock(heap, self.ty, shared)
            }
            ProcessCapSeed::FakeSecureRandom(shared) => {
                clock_random::restore_fake_secure_random(heap, self.ty, shared)
            }
            ProcessCapSeed::FakeFolder(shared) => {
                fake_files::restore_fake_folder(heap, self.ty, shared)
            }
            ProcessCapSeed::FakeNetwork(shared) => {
                network::restore_fake_network(heap, self.ty, shared)
            }
            ProcessCapSeed::FakeSqlite(shared) => {
                sqlite::restore_fake_sqlite(heap, self.ty, shared)
            }
            ProcessCapSeed::FakeCommand(shared) => {
                command::restore_fake_command(heap, self.ty, shared)
            }
            ProcessCapSeed::LocalRealConsole => Ok(heap.alloc_capability(
                Capability::Console,
                self.ty,
                Rc::new(ConsoleState::Real),
            )?),
            ProcessCapSeed::FakeHttpServer(seed) => {
                http_server::restore_worker_http_server(heap, self.ty, seed)
            }
        }
    }
}

impl WorkerHost {
    pub fn start(&self, cancel: Arc<AtomicBool>) -> Result<HostContext, HostError> {
        let mut host = HostContext::stdio(Vec::new(), Vec::new());
        #[cfg(unix)]
        {
            let duplicate = |fd: &Option<OwnedFd>| {
                fd.as_ref()
                    .map(|fd| rustix::io::fcntl_dupfd_cloexec(fd, 0))
                    .transpose()
                    .map_err(|_| HostError::Internal {
                        reason: "could not duplicate worker host folder",
                    })
            };
            host.root_fd = duplicate(&self.root)?;
            host.state_fd = duplicate(&self.state)?;
            host.resolver.force_fallback = self.force_fallback;
        }
        host.allowed_hosts = self.allowed_hosts.clone();
        host.read_only_sandbox = self.read_only;
        host.protect_service_stores = self.protect_service_stores;
        host.terminal_input = self.terminal_input;
        host.open_folders = Arc::clone(&self.folders);
        host.open_files = Arc::clone(&self.files);
        host.open_connections = Arc::clone(&self.connections);
        host.net_pools = Arc::clone(&self.net_pools);
        host.open_databases = Arc::clone(&self.databases);
        host.open_processes = Arc::clone(&self.processes);
        host.open_http_listeners = Arc::clone(&self.http_listeners);
        host.open_http_connections = Arc::clone(&self.http_connections);
        host.task_cancel = Some(cancel);
        Ok(host)
    }
}

impl WorkerCapability {
    pub fn into_process_capability(self) -> ProcessCapability {
        ProcessCapability {
            ty: self.ty,
            seed: ProcessCapSeed::Real(self),
        }
    }

    pub fn restore(
        &self,
        host: &mut HostContext,
        heap: &Heap,
        types: &TypeTable,
    ) -> Result<Value, HostError> {
        match &self.seed {
            Seed::Args(args) => {
                let list = heap.alloc_list(
                    args.iter()
                        .cloned()
                        .map(|text| heap.alloc_text(text))
                        .collect::<Result<_, _>>()?,
                )?;
                Ok(heap.alloc_capability(Capability::Args, self.ty, Rc::new(ArgsState { list }))?)
            }
            Seed::Env(entries) => {
                let text = super::find_text_type(types).unwrap_or_default();
                let mut map = mo_heap::table::MoMap::new(text, text);
                for (key, value) in entries {
                    map.set(
                        types,
                        heap,
                        heap.alloc_text(key.clone())?,
                        heap.alloc_text(value.clone())?,
                    )?;
                }
                let map = heap.alloc_map(map)?;
                Ok(heap.alloc_capability(Capability::Env, self.ty, Rc::new(EnvState { map }))?)
            }
            Seed::Console => Ok(heap.alloc_capability(
                Capability::Console,
                self.ty,
                Rc::new(ConsoleState::Real),
            )?),
            Seed::Clock(start) => clock_random::make_worker_clock(heap, self.ty, *start),
            Seed::Network(allowed) => network::make_real_network_restricted(
                heap,
                self.ty,
                allowed.clone(),
                &host.net_pools,
            ),
            Seed::HttpServer(seed) => http_server::restore_worker_http_server(heap, self.ty, seed),
            Seed::SecureRandom => clock_random::make_real_secure_random(heap, self.ty),
            #[cfg(unix)]
            Seed::Folder(kind, fd, protect) => super::real_files::make_real_folder_cap(
                heap,
                &host.open_folders,
                fd.as_fd(),
                *kind,
                *protect,
                self.ty,
            ),
            #[cfg(unix)]
            Seed::OpenFile(open_file) => {
                super::real_files::restore_worker_open_file(heap, self.ty, open_file)
            }
            #[cfg(unix)]
            Seed::Sqlite((fd, protect)) => super::sqlite::make_real_sqlite(
                heap,
                &host.open_folders,
                fd.as_fd(),
                *protect,
                self.ty,
            ),
            #[cfg(unix)]
            Seed::Command(seed) => {
                super::command::restore_worker(heap, &host.open_folders, seed, self.ty)
            }
        }
    }
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<WorkerHost>();
    assert_send::<WorkerCapability>();
};
