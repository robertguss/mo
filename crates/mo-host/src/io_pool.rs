use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use mo_bytecode::types::TypeTable;
use mo_def::HostOpId;
use mo_def::limits::MO_LIMIT_PROCESS_IO_WORKERS;
use mo_heap::saved::{decode_value, encode_value};
use mo_heap::{Heap, Value};

use crate::network::{
    AsyncConnRecv, AsyncConnRecvOutput, AsyncConnSend, AsyncConnSendOutput, AsyncNetConnect,
    AsyncNetConnectOutput,
};
use crate::{HostContext, HostError, WorkerCapability, WorkerHost};

type Job = Box<dyn FnOnce() + Send + 'static>;

pub struct IoPool {
    sender: Option<mpsc::Sender<Job>>,
    rx: Arc<Mutex<mpsc::Receiver<Job>>>,
    workers: Vec<thread::JoinHandle<()>>,
    max_workers: usize,
    in_flight: Arc<AtomicUsize>,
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
        let (tx, rx) = mpsc::channel::<Job>();
        Self {
            sender: Some(tx),
            rx: Arc::new(Mutex::new(rx)),
            workers: Vec::new(),
            max_workers: cap,
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn submit<F>(&mut self, job: F)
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
                                task();
                                in_flight.fetch_sub(1, Ordering::AcqRel);
                            }
                            Err(_) => break,
                        }
                    }
                })
            {
                self.workers.push(handle);
            }
        }
        if let Some(tx) = &self.sender
            && tx.send(Box::new(job)).is_err()
        {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for IoPool {
    fn drop(&mut self) {
        self.sender.take();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

struct PureHostIo {
    host: WorkerHost,
    cap: WorkerCapability,
    types: TypeTable,
    op: HostOpId,
    result_ty: u32,
    arg_types: Vec<u32>,
    encoded_args: Vec<Vec<u8>>,
    heap_limit: usize,
    cancel: Arc<AtomicBool>,
}

enum BlockingIoWorkInner {
    NetConnect(AsyncNetConnect),
    ConnSend(AsyncConnSend),
    ConnRecv(AsyncConnRecv),
    PureHostOp(Box<PureHostIo>),
}

pub struct BlockingIoWork(BlockingIoWorkInner);

enum BlockingIoDoneInner {
    NetConnect(AsyncNetConnectOutput),
    ConnSend(AsyncConnSendOutput),
    ConnRecv(AsyncConnRecvOutput),
    PureHostOp(Result<Vec<u8>, HostError>),
}

pub struct BlockingIoDone(BlockingIoDoneInner);

pub struct PendingBlockingIo {
    work: Option<BlockingIoWork>,
    result_ty: u32,
    conn_cap: Option<Value>,
    net_cap: Option<Value>,
    host_arg: Option<Value>,
    port_arg: i64,
}

impl PendingBlockingIo {
    pub fn take_work(&mut self) -> Option<BlockingIoWork> {
        self.work.take()
    }
}

impl BlockingIoWork {
    pub fn execute(self) -> BlockingIoDone {
        match self.0 {
            BlockingIoWorkInner::NetConnect(req) => {
                BlockingIoDone(BlockingIoDoneInner::NetConnect(req.run()))
            }
            BlockingIoWorkInner::ConnSend(req) => {
                BlockingIoDone(BlockingIoDoneInner::ConnSend(req.run()))
            }
            BlockingIoWorkInner::ConnRecv(req) => {
                BlockingIoDone(BlockingIoDoneInner::ConnRecv(req.run()))
            }
            BlockingIoWorkInner::PureHostOp(pure) => {
                let PureHostIo {
                    host,
                    cap,
                    types,
                    op,
                    result_ty,
                    arg_types,
                    encoded_args,
                    heap_limit,
                    cancel,
                } = *pure;
                let res = (|| -> Result<Vec<u8>, HostError> {
                    let mut worker_host = host.start(cancel)?;
                    let heap = Heap::new(heap_limit);
                    let cap_val = cap.restore(&mut worker_host, &heap, &types)?;
                    let mut args = Vec::with_capacity(1 + encoded_args.len());
                    args.push(cap_val);
                    for (bytes, &ty) in encoded_args.iter().zip(arg_types.iter().skip(1)) {
                        let v = decode_value(&heap, &types, ty, bytes).map_err(|_| {
                            HostError::Internal {
                                reason: "could not decode blocking host operation argument",
                            }
                        })?;
                        args.push(v);
                    }
                    let val =
                        worker_host.call_typed(&heap, &types, op, result_ty, &args, &arg_types)?;
                    let mut out = Vec::new();
                    encode_value(&types, result_ty, &val, &mut out).map_err(|_| {
                        HostError::Internal {
                            reason: "could not encode blocking host operation result",
                        }
                    })?;
                    Ok(out)
                })();
                BlockingIoDone(BlockingIoDoneInner::PureHostOp(res))
            }
        }
    }
}

pub struct BlockingIoRequest<'a> {
    pub types: &'a TypeTable,
    pub op: HostOpId,
    pub result_ty: u32,
    pub args: &'a [Value],
    pub arg_types: &'a [u32],
    pub heap_limit: usize,
    pub cancel: Arc<AtomicBool>,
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
        heap_limit,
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
            }))
        }
        HostOpId::CommandRunRaw
        | HostOpId::CommandRunStdinRaw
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
        | HostOpId::FilesStatRaw
        | HostOpId::FilesTempFolder
        | HostOpId::ReadfilesReadText
        | HostOpId::ReadfilesReadBytes
        | HostOpId::ReadfilesList
        | HostOpId::ReadfilesEntries
        | HostOpId::ReadfilesExists
        | HostOpId::ReadfilesStatRaw => {
            if args.is_empty() || arg_types.len() != args.len() {
                return Ok(None);
            }
            let Some(cap) = host.fork_worker_capability(&args[0]) else {
                return Ok(None);
            };
            let Some(worker_host) = host.fork_worker_host() else {
                return Ok(None);
            };
            let mut encoded_args = Vec::with_capacity(args.len().saturating_sub(1));
            for (val, &ty) in args.iter().skip(1).zip(arg_types.iter().skip(1)) {
                let mut bytes = Vec::new();
                if encode_value(types, ty, val, &mut bytes).is_err() {
                    return Ok(None);
                }
                encoded_args.push(bytes);
            }
            Ok(Some(PendingBlockingIo {
                work: Some(BlockingIoWork(BlockingIoWorkInner::PureHostOp(Box::new(
                    PureHostIo {
                        host: worker_host,
                        cap,
                        types: types.clone(),
                        op,
                        result_ty,
                        arg_types: arg_types.to_vec(),
                        encoded_args,
                        heap_limit,
                        cancel,
                    },
                )))),
                result_ty,
                conn_cap: None,
                net_cap: None,
                host_arg: None,
                port_arg: 0,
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
        BlockingIoDoneInner::PureHostOp(res) => {
            let bytes = res?;
            decode_value(heap, types, pending.result_ty, &bytes).map_err(|err| match err {
                mo_heap::saved::SavedError::Memory => HostError::OutOfMemory {
                    value_bytes_limit: false,
                },
                _ => HostError::Internal {
                    reason: "could not decode blocking host operation result",
                },
            })
        }
    }
}
