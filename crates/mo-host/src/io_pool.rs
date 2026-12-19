use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::{
    MO_LIMIT_PROCESS_IO_WORKERS, MO_LIMIT_PROCESS_MAX_CHILDREN, MO_LIMIT_SAVED_BYTES,
};
use mo_heap::saved::{SavedError, decode_message, encode_message_charged};
use mo_heap::{ChargedBytes, Heap, HeapBudget, Value};

use crate::network::{
    AsyncConnRecv, AsyncConnRecvOutput, AsyncConnSend, AsyncConnSendOutput, AsyncNetConnect,
    AsyncNetConnectOutput,
};
use crate::{HostContext, HostError, WorkerCapability, WorkerHost};

const IO_TRANSFER_BYTES: usize = (MO_LIMIT_SAVED_BYTES as usize) + 65536;

type Job = Box<dyn FnOnce(bool) + Send + 'static>;

struct InFlightGuard<'a>(&'a AtomicUsize);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PoolInner {
    sender: Option<mpsc::SyncSender<Job>>,
    rx: Arc<Mutex<mpsc::Receiver<Job>>>,
    workers: Vec<thread::JoinHandle<()>>,
    max_workers: usize,
    in_flight: Arc<AtomicUsize>,
}

impl PoolInner {
    fn submit_job<F>(&mut self, job: F) -> Result<(), F>
    where
        F: FnOnce() + Send + 'static,
    {
        let current_in_flight = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        if self.workers.len() < self.max_workers && current_in_flight > self.workers.len() {
            let rx = Arc::clone(&self.rx);
            let in_flight = Arc::clone(&self.in_flight);
            if let Ok(handle) = thread::Builder::new()
                .name("mo-io-worker".to_string())
                .spawn(move || {
                    loop {
                        let next = {
                            let guard =
                                rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.recv()
                        };
                        match next {
                            Ok(task) => {
                                let _guard = InFlightGuard(&in_flight);
                                let _ = catch_unwind(AssertUnwindSafe(|| task(false)));
                            }
                            Err(_) => break,
                        }
                    }
                })
            {
                self.workers.push(handle);
            }
        }
        if self.workers.is_empty() {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err(job);
        }
        let holder = Arc::new(Mutex::new(Some(job)));
        let worker_holder = Arc::clone(&holder);
        let wrapped: Job = Box::new(move |_aborted| {
            if let Some(f) = worker_holder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                f();
            }
        });
        if let Some(tx) = &self.sender
            && tx.try_send(wrapped).is_ok()
        {
            return Ok(());
        }
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
        #[expect(
            clippy::expect_used,
            reason = "job was not sent to any worker when send failed"
        )]
        let recovered = holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("unsent job still present");
        Err(recovered)
    }
}

pub struct IoPool {
    inner: Arc<Mutex<PoolInner>>,
    #[cfg(unix)]
    reactor: Option<crate::reactor::SocketReactor>,
}

impl Default for IoPool {
    fn default() -> Self {
        Self::new(MO_LIMIT_PROCESS_IO_WORKERS as usize)
    }
}

impl IoPool {
    #[must_use]
    pub fn new(max_workers: usize) -> Self {
        let cap = max_workers.clamp(1, MO_LIMIT_PROCESS_IO_WORKERS as usize);
        let (tx, rx) = mpsc::sync_channel::<Job>(MO_LIMIT_PROCESS_MAX_CHILDREN as usize);
        Self {
            inner: Arc::new(Mutex::new(PoolInner {
                sender: Some(tx),
                rx: Arc::new(Mutex::new(rx)),
                workers: Vec::new(),
                max_workers: cap,
                in_flight: Arc::new(AtomicUsize::new(0)),
            })),
            #[cfg(unix)]
            reactor: None,
        }
    }

    pub fn wake_reactor(&self) {
        #[cfg(unix)]
        if let Some(ref reactor) = self.reactor {
            reactor.wake();
        }
    }

    pub fn submit<F>(&mut self, job: F) -> Result<(), F>
    where
        F: FnOnce() + Send + 'static,
    {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .submit_job(job)
    }

    pub fn submit_blocking<F>(&mut self, work: BlockingIoWork, on_done: F)
    where
        F: FnOnce(BlockingIoDone) + Send + 'static,
    {
        if let Err(fallback) = self.try_submit_blocking(work, on_done) {
            fallback();
        }
    }

    pub fn try_submit_blocking<F>(
        &mut self,
        work: BlockingIoWork,
        on_done: F,
    ) -> Result<(), Box<dyn FnOnce() + Send + 'static>>
    where
        F: FnOnce(BlockingIoDone) + Send + 'static,
    {
        #[cfg(unix)]
        let work = {
            if matches!(
                work.0,
                BlockingIoWorkInner::HttpServer(_)
                    | BlockingIoWorkInner::NetConnect(_)
                    | BlockingIoWorkInner::ConnSend(_)
                    | BlockingIoWorkInner::ConnRecv(_)
            ) && self.reactor.is_none()
            {
                self.reactor = crate::reactor::SocketReactor::new().ok();
            }
            if let Some(ref reactor) = self.reactor {
                match work.0 {
                    BlockingIoWorkInner::HttpServer(http_work) => {
                        http_work.submit_to_reactor(
                            reactor,
                            Box::new(move |done| {
                                on_done(BlockingIoDone(BlockingIoDoneInner::HttpServer(done)));
                            }),
                        );
                        return Ok(());
                    }
                    BlockingIoWorkInner::ConnSend(req) => {
                        reactor.submit(req.into_reactor_op(Box::new(move |out| {
                            on_done(BlockingIoDone(BlockingIoDoneInner::ConnSend(out)));
                        })));
                        return Ok(());
                    }
                    BlockingIoWorkInner::ConnRecv(req) => {
                        reactor.submit(req.into_reactor_op(Box::new(move |out| {
                            on_done(BlockingIoDone(BlockingIoDoneInner::ConnRecv(out)));
                        })));
                        return Ok(());
                    }
                    BlockingIoWorkInner::NetConnect(req) => {
                        if req.is_ip_literal() {
                            req.submit_ip_to_reactor(
                                reactor,
                                Box::new(move |out| {
                                    on_done(BlockingIoDone(BlockingIoDoneInner::NetConnect(out)));
                                }),
                            );
                            return Ok(());
                        }
                        let control = reactor.control();
                        let on_done_slot = Arc::new(Mutex::new(Some(on_done)));
                        let on_done_inner = Arc::clone(&on_done_slot);
                        let dns_job = move || {
                            let ran = catch_unwind(AssertUnwindSafe(move || {
                                req.resolve_dns_and_submit(
                                    &control,
                                    Box::new(move |out| {
                                        if let Some(cb) = on_done_inner
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .take()
                                        {
                                            cb(BlockingIoDone(BlockingIoDoneInner::NetConnect(
                                                out,
                                            )));
                                        }
                                    }),
                                );
                            }));
                            if ran.is_err()
                                && let Some(cb) = on_done_slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .take()
                            {
                                cb(BlockingIoDone(BlockingIoDoneInner::Panicked));
                            }
                        };
                        if let Err(fallback) = self.submit(dns_job) {
                            return Err(Box::new(fallback));
                        }
                        return Ok(());
                    }
                    other @ BlockingIoWorkInner::PureHostOp(_) => BlockingIoWork(other),
                }
            } else {
                work
            }
        };
        if let Err(fallback) = self.submit(move || on_done(work.execute())) {
            return Err(Box::new(fallback));
        }
        Ok(())
    }
}

impl Drop for IoPool {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            self.reactor.take();
        }
        let handles = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.sender.take();
            std::mem::take(&mut guard.workers)
        };
        let cur_id = thread::current().id();
        for handle in handles {
            if handle.thread().id() != cur_id {
                let _ = handle.join();
            }
        }
    }
}

enum WorkerCapSource {
    Forked(WorkerCapability),
    Database {
        ty: u32,
        loan: crate::sqlite::WorkerDbLoan,
    },
    #[cfg(unix)]
    Process {
        ty: u32,
        loan: crate::command::WorkerProcessLoan,
    },
}

enum ReturnedLoan {
    Database(crate::sqlite::WorkerDbLoan),
    #[cfg(unix)]
    Process(crate::command::WorkerProcessLoan),
}

enum PureIoPayload {
    Message(ChargedBytes),
    #[cfg(unix)]
    OpenedFile(crate::real_files::OpenedRealFile),
    OpenedDatabase(crate::sqlite::OpenedRealDatabase),
    #[cfg(unix)]
    SpawnedProcess(crate::command::SpawnedRealProcess),
}

struct PureHostIo {
    host: WorkerHost,
    cap: WorkerCapSource,
    types: TypeTable,
    op: HostOpId,
    result_ty: u32,
    arg_types: Vec<u32>,
    encoded_args: Vec<ChargedBytes>,
    heap_budget: HeapBudget,
    cancel: Arc<AtomicBool>,
}

enum BlockingIoWorkInner {
    NetConnect(AsyncNetConnect),
    ConnSend(AsyncConnSend),
    ConnRecv(AsyncConnRecv),
    HttpServer(crate::http_server::AsyncHttpWork),
    PureHostOp(Box<PureHostIo>),
}

pub struct BlockingIoWork(BlockingIoWorkInner);

impl BlockingIoWork {
    #[must_use]
    pub fn from_http(work: crate::http_server::AsyncHttpWork) -> Self {
        Self(BlockingIoWorkInner::HttpServer(work))
    }
}

struct PureHostOpDone {
    loan: Option<ReturnedLoan>,
    result: Result<PureIoPayload, HostError>,
}

enum BlockingIoDoneInner {
    NetConnect(AsyncNetConnectOutput),
    ConnSend(AsyncConnSendOutput),
    ConnRecv(AsyncConnRecvOutput),
    HttpServer(crate::http_server::AsyncHttpDone),
    PureHostOp(Box<PureHostOpDone>),
    Panicked,
}

pub struct BlockingIoDone(BlockingIoDoneInner);

impl BlockingIoDone {
    #[must_use]
    pub fn panicked() -> Self {
        Self(BlockingIoDoneInner::Panicked)
    }

    pub fn into_http_accept(
        self,
    ) -> Result<
        Result<crate::http_server::AcceptedExchange, crate::http_server::HttpServerErr>,
        HostError,
    > {
        match self.0 {
            BlockingIoDoneInner::HttpServer(done) => match done.0 {
                crate::http_server::AsyncHttpDoneInner::Accepted(res) => Ok(res),
                _ => Err(HostError::Internal {
                    reason: "unexpected blocking IO completion for HTTP accept",
                }),
            },
            BlockingIoDoneInner::Panicked => Err(HostError::Internal {
                reason: "blocking HTTP accept worker panicked",
            }),
            _ => Err(HostError::Internal {
                reason: "unexpected blocking IO completion for HTTP accept",
            }),
        }
    }
}

pub struct PendingBlockingIo {
    work: Option<BlockingIoWork>,
    result_ty: u32,
    conn_cap: Option<Value>,
    net_cap: Option<Value>,
    host_arg: Option<Value>,
    port_arg: i64,
    loaned_cap: Option<Value>,
}

impl PendingBlockingIo {
    pub fn take_work(&mut self) -> Option<BlockingIoWork> {
        self.work.take()
    }
}

fn extract_pure_payload(
    budget: &HeapBudget,
    op: HostOpId,
    types: &TypeTable,
    result_ty: u32,
    val: &Value,
) -> Result<PureIoPayload, HostError> {
    #[cfg(unix)]
    if matches!(op, HostOpId::FilesOpen | HostOpId::ReadfilesOpen)
        && let Some(opened) = crate::real_files::extract_opened_file(types, result_ty, val)
    {
        return Ok(PureIoPayload::OpenedFile(opened));
    }
    if op == HostOpId::SqliteOpen
        && let Some(opened) = crate::sqlite::extract_opened_database(types, result_ty, val)
    {
        return Ok(PureIoPayload::OpenedDatabase(opened));
    }
    #[cfg(unix)]
    if op == HostOpId::CommandSpawnExec
        && let Some(spawned) = crate::command::extract_spawned_process(types, result_ty, val)
    {
        return Ok(PureIoPayload::SpawnedProcess(spawned));
    }
    let out = encode_message_charged(budget, types, result_ty, val, IO_TRANSFER_BYTES).map_err(
        |err| match err {
            SavedError::Memory => HostError::OutOfMemory {
                value_bytes_limit: false,
            },
            _ => HostError::Internal {
                reason: "could not encode blocking host operation result",
            },
        },
    )?;
    Ok(PureIoPayload::Message(out))
}

fn run_pure_host_io(
    mut pure: PureHostIo,
) -> (Option<ReturnedLoan>, Result<PureIoPayload, HostError>) {
    let heap = Heap::with_budget(pure.heap_budget.clone());
    let mut returned_loan = None;
    let serialize_db_close = matches!(&pure.cap, WorkerCapSource::Database { .. });
    let mut cap_holder: Option<Value> = None;

    if pure.cancel.load(Ordering::Acquire) {
        let returned = match pure.cap {
            WorkerCapSource::Database { loan, .. } => Some(ReturnedLoan::Database(loan)),
            #[cfg(unix)]
            WorkerCapSource::Process { loan, .. } => Some(ReturnedLoan::Process(loan)),
            WorkerCapSource::Forked(_) => None,
        };
        return (
            returned,
            Err(HostError::Internal {
                reason: "blocking host operation cancelled",
            }),
        );
    }

    let result = (|| -> Result<PureIoPayload, HostError> {
        let mut worker_host = pure.host.start(Arc::clone(&pure.cancel))?;
        let cap_val = match &mut pure.cap {
            WorkerCapSource::Forked(cap) => cap.restore(&mut worker_host, &heap, &pure.types)?,
            WorkerCapSource::Database { ty, loan } => {
                crate::sqlite::restore_worker_loan_on_worker(&heap, *ty, loan)?
            }
            #[cfg(unix)]
            WorkerCapSource::Process { ty, loan } => {
                crate::command::restore_worker_process_on_worker(&heap, *ty, loan)?
            }
        };
        cap_holder = Some(cap_val.clone());
        let mut args = Vec::with_capacity(1 + pure.encoded_args.len());
        args.push(cap_val);
        for (bytes, &ty) in pure.encoded_args.iter().zip(pure.arg_types.iter().skip(1)) {
            let v =
                decode_message(&heap, &pure.types, ty, bytes.as_slice()).map_err(
                    |err| match err {
                        SavedError::Memory => HostError::OutOfMemory {
                            value_bytes_limit: false,
                        },
                        _ => HostError::Internal {
                            reason: "could not decode blocking host operation argument",
                        },
                    },
                )?;
            args.push(v);
        }
        pure.encoded_args.clear();
        let val = worker_host.call_typed(
            &heap,
            &pure.types,
            pure.op,
            pure.result_ty,
            &args,
            &pure.arg_types,
        )?;
        extract_pure_payload(
            &pure.heap_budget,
            pure.op,
            &pure.types,
            pure.result_ty,
            &val,
        )
    })();

    if let Some(ref cap_val) = cap_holder {
        match &pure.cap {
            WorkerCapSource::Database { .. } => {
                if let Some(loan) = crate::sqlite::reclaim_worker_loan(cap_val, serialize_db_close)
                {
                    returned_loan = Some(ReturnedLoan::Database(loan));
                }
            }
            #[cfg(unix)]
            WorkerCapSource::Process { .. } => {
                if let Some(loan) = crate::command::reclaim_worker_process(cap_val) {
                    returned_loan = Some(ReturnedLoan::Process(loan));
                }
            }
            WorkerCapSource::Forked(_) => {}
        }
    } else {
        match pure.cap {
            WorkerCapSource::Database { loan, .. } => {
                returned_loan = Some(ReturnedLoan::Database(loan));
            }
            #[cfg(unix)]
            WorkerCapSource::Process { loan, .. } => {
                returned_loan = Some(ReturnedLoan::Process(loan));
            }
            WorkerCapSource::Forked(_) => {}
        }
    }

    (returned_loan, result)
}

impl BlockingIoWork {
    pub fn execute(self) -> BlockingIoDone {
        let res = catch_unwind(AssertUnwindSafe(|| match self.0 {
            BlockingIoWorkInner::NetConnect(req) => BlockingIoDoneInner::NetConnect(req.run()),
            BlockingIoWorkInner::ConnSend(req) => BlockingIoDoneInner::ConnSend(req.run()),
            BlockingIoWorkInner::ConnRecv(req) => BlockingIoDoneInner::ConnRecv(req.run()),
            BlockingIoWorkInner::HttpServer(req) => BlockingIoDoneInner::HttpServer(req.run()),
            BlockingIoWorkInner::PureHostOp(pure) => {
                let (loan, result) = run_pure_host_io(*pure);
                BlockingIoDoneInner::PureHostOp(Box::new(PureHostOpDone { loan, result }))
            }
        }));
        match res {
            Ok(inner) => BlockingIoDone(inner),
            Err(_) => BlockingIoDone::panicked(),
        }
    }
}

pub struct BlockingIoRequest<'a> {
    pub types: &'a TypeTable,
    pub op: HostOpId,
    pub result_ty: u32,
    pub args: &'a [Value],
    pub arg_types: &'a [u32],
    pub heap_budget: HeapBudget,
    pub cancel: Arc<AtomicBool>,
}

fn prepare_cap_source(
    host: &mut HostContext,
    op: HostOpId,
    args: &[Value],
) -> Option<(WorkerCapSource, Option<Value>)> {
    match op {
        HostOpId::SqliteOpen => {
            #[cfg(unix)]
            if host.sqlite_pool.is_some() {
                return None;
            }
            let cap = host.fork_worker_capability(&args[0])?;
            Some((WorkerCapSource::Forked(cap), None))
        }
        HostOpId::SqliteRun
        | HostOpId::SqliteQuery
        | HostOpId::SqliteExecute
        | HostOpId::SqliteExecBatch => {
            let (ty, loan) = crate::sqlite::take_worker_database(&args[0])?;
            Some((
                WorkerCapSource::Database { ty, loan },
                Some(args[0].clone()),
            ))
        }
        #[cfg(unix)]
        HostOpId::CommandProcessWait | HostOpId::CommandProcessWriteStdin => {
            let (ty, loan) = crate::command::take_worker_process(&args[0], op, args)?;
            Some((WorkerCapSource::Process { ty, loan }, Some(args[0].clone())))
        }
        _ => {
            let cap = host.fork_worker_capability(&args[0])?;
            Some((WorkerCapSource::Forked(cap), None))
        }
    }
}

fn restore_loan_on_abort(loaned_cap: &Option<Value>, cap_src: WorkerCapSource) {
    let Some(target) = loaned_cap else {
        return;
    };
    match cap_src {
        WorkerCapSource::Database { loan, .. } => {
            crate::sqlite::return_worker_database(target, loan);
        }
        #[cfg(unix)]
        WorkerCapSource::Process { loan, .. } => {
            crate::command::return_worker_process(target, loan);
        }
        WorkerCapSource::Forked(_) => {}
    }
}

pub fn prepare_blocking_io(
    host: &mut HostContext,
    req: BlockingIoRequest<'_>,
) -> Result<Option<PendingBlockingIo>, HostError> {
    let BlockingIoRequest {
        types,
        op,
        result_ty,
        args,
        arg_types,
        heap_budget,
        cancel,
    } = req;
    if host.trace_mode.is_some() || host.chaos.is_some() {
        return Ok(None);
    }
    match op {
        HostOpId::NetworkConnect | HostOpId::NetworkConnectSecure => {
            let Some(req) = crate::network::prepare_async_connect(
                &host.open_connections,
                op == HostOpId::NetworkConnectSecure,
                args,
                cancel,
            )?
            else {
                return Ok(None);
            };
            Ok(Some(PendingBlockingIo {
                work: Some(BlockingIoWork(BlockingIoWorkInner::NetConnect(req))),
                result_ty,
                conn_cap: None,
                net_cap: Some(args[0].clone()),
                host_arg: Some(args[1].clone()),
                port_arg: args[2].as_int(),
                loaned_cap: None,
            }))
        }
        HostOpId::ConnectionSend => {
            let Some(req) = crate::network::prepare_async_send(args, cancel) else {
                return Ok(None);
            };
            Ok(Some(PendingBlockingIo {
                work: Some(BlockingIoWork(BlockingIoWorkInner::ConnSend(req))),
                result_ty,
                conn_cap: Some(args[0].clone()),
                net_cap: None,
                host_arg: None,
                port_arg: 0,
                loaned_cap: None,
            }))
        }
        HostOpId::ConnectionReceive => {
            let Some(req) = crate::network::prepare_async_recv(args, cancel)? else {
                return Ok(None);
            };
            Ok(Some(PendingBlockingIo {
                work: Some(BlockingIoWork(BlockingIoWorkInner::ConnRecv(req))),
                result_ty,
                conn_cap: Some(args[0].clone()),
                net_cap: None,
                host_arg: None,
                port_arg: 0,
                loaned_cap: None,
            }))
        }
        HostOpId::CommandRunExec
        | HostOpId::CommandSpawnExec
        | HostOpId::CommandProcessWait
        | HostOpId::CommandProcessWriteStdin
        | HostOpId::SqliteOpen
        | HostOpId::SqliteRun
        | HostOpId::SqliteQuery
        | HostOpId::SqliteExecute
        | HostOpId::SqliteExecBatch
        | HostOpId::FilesOpen
        | HostOpId::ReadfilesOpen
        | HostOpId::FilesReadAt
        | HostOpId::FilesWriteAt
        | HostOpId::FilesSize
        | HostOpId::FilesTruncate
        | HostOpId::FilesSync
        | HostOpId::FilesLockShared
        | HostOpId::FilesLockExclusive
        | HostOpId::FilesUnlock
        | HostOpId::FilesReadText
        | HostOpId::FilesReadBytes
        | HostOpId::FilesWriteText
        | HostOpId::FilesWriteBytes
        | HostOpId::FilesAppendText
        | HostOpId::FilesRemove
        | HostOpId::FilesMakeFolder
        | HostOpId::FilesRemoveFolder
        | HostOpId::FilesRemoveAll
        | HostOpId::FilesRename
        | HostOpId::FilesList
        | HostOpId::FilesEntries
        | HostOpId::FilesExists
        | HostOpId::FilesStat
        | HostOpId::FilesTempFolder
        | HostOpId::ReadfilesReadText
        | HostOpId::ReadfilesReadBytes
        | HostOpId::ReadfilesList
        | HostOpId::ReadfilesEntries
        | HostOpId::ReadfilesExists
        | HostOpId::ReadfilesStat => {
            if args.is_empty() || arg_types.len() != args.len() {
                return Ok(None);
            }
            let Some(worker_host) = host.fork_worker_host() else {
                return Ok(None);
            };
            let Some((cap_src, loaned_cap)) = prepare_cap_source(host, op, args) else {
                return Ok(None);
            };
            let mut encoded_args = Vec::with_capacity(args.len().saturating_sub(1));
            for (val, &ty) in args.iter().skip(1).zip(arg_types.iter().skip(1)) {
                match encode_message_charged(&heap_budget, types, ty, val, IO_TRANSFER_BYTES) {
                    Ok(bytes) => encoded_args.push(bytes),
                    Err(SavedError::Memory) => {
                        restore_loan_on_abort(&loaned_cap, cap_src);
                        return Err(HostError::OutOfMemory {
                            value_bytes_limit: false,
                        });
                    }
                    Err(_) => {
                        restore_loan_on_abort(&loaned_cap, cap_src);
                        return Ok(None);
                    }
                }
            }
            Ok(Some(PendingBlockingIo {
                work: Some(BlockingIoWork(BlockingIoWorkInner::PureHostOp(Box::new(
                    PureHostIo {
                        host: worker_host,
                        cap: cap_src,
                        types: types.clone(),
                        op,
                        result_ty,
                        arg_types: arg_types.to_vec(),
                        encoded_args,
                        heap_budget,
                        cancel,
                    },
                )))),
                result_ty,
                conn_cap: None,
                net_cap: None,
                host_arg: None,
                port_arg: 0,
                loaned_cap,
            }))
        }
        HostOpId::HttpExchangeRequest
        | HostOpId::HttpExchangeBodyReader
        | HostOpId::HttpExchangeRespond
        | HostOpId::HttpExchangeStartStream
        | HostOpId::HttpExchangeStartSse
        | HostOpId::HttpExchangeUpgradeWs
        | HostOpId::HttpBodyReaderNext
        | HostOpId::HttpBodyWriterWrite
        | HostOpId::HttpBodyWriterFinish
        | HostOpId::HttpSseSend
        | HostOpId::HttpSsePing
        | HostOpId::HttpWsReceive
        | HostOpId::HttpWsSendText
        | HostOpId::HttpWsSendBytes
        | HostOpId::HttpWsPing
        | HostOpId::HttpWsClose => {
            let Some(work) = crate::http_server::prepare_blocking_http_io(op, args, cancel)? else {
                return Ok(None);
            };
            Ok(Some(PendingBlockingIo {
                work: Some(BlockingIoWork(BlockingIoWorkInner::HttpServer(work))),
                result_ty,
                conn_cap: None,
                net_cap: None,
                host_arg: None,
                port_arg: 0,
                loaned_cap: None,
            }))
        }
        _ => Ok(None),
    }
}

pub fn finish_blocking_io(
    heap: &Heap,
    types: &TypeTable,
    pending: PendingBlockingIo,
    done: BlockingIoDone,
) -> Result<Value, HostError> {
    match done.0 {
        BlockingIoDoneInner::NetConnect(out) => crate::network::finish_async_connect(
            heap,
            types,
            pending.result_ty,
            pending.net_cap.as_ref(),
            pending.host_arg.as_ref(),
            pending.port_arg,
            out,
        ),
        BlockingIoDoneInner::ConnSend(out) => crate::network::finish_async_send(
            heap,
            types,
            pending.result_ty,
            pending.conn_cap.as_ref(),
            out,
        ),
        BlockingIoDoneInner::ConnRecv(out) => crate::network::finish_async_recv(
            heap,
            types,
            pending.result_ty,
            pending.conn_cap.as_ref(),
            out,
        ),
        BlockingIoDoneInner::HttpServer(out) => {
            crate::http_server::finish_blocking_http_io(heap, types, pending.result_ty, out)
        }
        BlockingIoDoneInner::PureHostOp(done_op) => {
            let PureHostOpDone { loan, result } = *done_op;
            if let (Some(target), Some(returned)) = (&pending.loaned_cap, loan) {
                match returned {
                    ReturnedLoan::Database(db_loan) => {
                        crate::sqlite::return_worker_database(target, db_loan);
                    }
                    #[cfg(unix)]
                    ReturnedLoan::Process(proc_loan) => {
                        crate::command::return_worker_process(target, proc_loan);
                    }
                }
            }
            match result? {
                PureIoPayload::Message(bytes) => {
                    decode_message(heap, types, pending.result_ty, bytes.as_slice()).map_err(
                        |err| match err {
                            SavedError::Memory => HostError::OutOfMemory {
                                value_bytes_limit: false,
                            },
                            _ => HostError::Internal {
                                reason: "could not decode blocking host operation result",
                            },
                        },
                    )
                }
                #[cfg(unix)]
                PureIoPayload::OpenedFile(opened) => {
                    crate::real_files::wrap_opened_file(heap, types, pending.result_ty, opened)
                }
                PureIoPayload::OpenedDatabase(opened) => {
                    crate::sqlite::wrap_opened_database(heap, types, pending.result_ty, opened)
                }
                #[cfg(unix)]
                PureIoPayload::SpawnedProcess(spawned) => {
                    crate::command::wrap_spawned_process(heap, types, pending.result_ty, spawned)
                }
            }
        }
        BlockingIoDoneInner::Panicked => Err(HostError::Internal {
            reason: "blocking host operation worker panicked",
        }),
    }
}
