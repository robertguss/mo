use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use mio::Interest;

use crate::reactor::{OpReg, ReactorOp, StepStatus};
use crate::websocket::{self, PONG, Step};

use super::wire::{
    AcceptStep, BodyFraming, BodyReadMode, BodyStep, ExchangeWriteComplete, ExchangeWritePost,
    HeadParseStep, IoStep, ParsedHead, PreparedExchangeWrite, PreparedWsWrite, RealExchangeInner,
    RealListenerInner, RealWsInner, body_mode_from_framing,
};
use super::{
    AcceptedExchange, AsyncHttpDone, AsyncHttpDoneInner, AsyncHttpWork, AsyncHttpWorkInner,
    ExchangeImpl, HttpServerErr, ParsedRequest, WsMsg,
};

const READ_STEP_BUDGET: usize = 8;
const BAD_REQUEST_WIRE: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
const CONTINUE_WIRE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
const REJECT_WRITE_CAP_MS: u64 = 2000;

type DoneCallback = Box<dyn FnOnce(AsyncHttpDone) + Send + 'static>;

fn deliver(on_done: &mut Option<DoneCallback>, inner: AsyncHttpDoneInner) {
    if let Some(cb) = on_done.take() {
        cb(AsyncHttpDone(inner));
    }
}

fn close_exchange_with_reg(ex: &mut RealExchangeInner, reg: &mut OpReg<'_>) {
    if let Some(fd) = ex.stream_fd() {
        reg.will_close_fd(fd);
    }
    ex.close_stream();
}

fn close_ws_with_reg(ws: &mut RealWsInner, reg: &mut OpReg<'_>) {
    if let Some(fd) = ws.stream_fd() {
        reg.will_close_fd(fd);
    }
    ws.close_transport();
}

pub(crate) fn into_reactor_op(work: AsyncHttpWork, on_done: DoneCallback) -> Box<dyn ReactorOp> {
    match work.0 {
        AsyncHttpWorkInner::Accept {
            listener,
            deadline,
            cancel,
            upgrade_wake,
        } => Box::new(AcceptOp {
            listener,
            deadline,
            cancel,
            upgrade_wake,
            result: None,
            on_done: Some(on_done),
        }),
        AsyncHttpWorkInner::ReadRequest {
            exchange,
            started_at,
            cancel,
        } => Box::new(HeadAndBodyOp::new(
            exchange,
            started_at,
            cancel,
            HeadMode::FullRequest,
            on_done,
        )),
        AsyncHttpWorkInner::BodyReader {
            exchange,
            started_at,
            cancel,
        } => Box::new(HeadAndBodyOp::new(
            exchange,
            started_at,
            cancel,
            HeadMode::BodyReaderOnly,
            on_done,
        )),
        AsyncHttpWorkInner::BodyReaderNext {
            exchange,
            max_bytes,
            deadline,
            cancel,
        } => Box::new(BodyReaderNextOp {
            exchange,
            max_bytes,
            deadline,
            cancel,
            result: None,
            on_done: Some(on_done),
        }),
        AsyncHttpWorkInner::WriteResponse {
            exchange,
            status,
            headers,
            body,
            cancel,
        } => Box::new(ExchangeWriteOp::new(
            exchange,
            ExchangeWritePrep::Response {
                status,
                headers,
                body,
            },
            ExchangeWriteKind::Unit,
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::StartStream {
            exchange,
            status,
            headers,
            cancel,
        } => Box::new(ExchangeWriteOp::new(
            exchange,
            ExchangeWritePrep::StartStream { status, headers },
            ExchangeWriteKind::StartStream,
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::BodyWriterWrite {
            exchange,
            bytes,
            cancel,
        } => Box::new(ExchangeWriteOp::new(
            exchange,
            ExchangeWritePrep::StreamChunk(bytes),
            ExchangeWriteKind::Unit,
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::BodyWriterFinish { exchange, cancel } => {
            Box::new(ExchangeWriteOp::new(
                exchange,
                ExchangeWritePrep::FinishStream,
                ExchangeWriteKind::Unit,
                cancel,
                on_done,
            ))
        }
        AsyncHttpWorkInner::StartSse {
            exchange,
            headers,
            cancel,
        } => Box::new(ExchangeWriteOp::new(
            exchange,
            ExchangeWritePrep::StartSse(headers),
            ExchangeWriteKind::StartSse,
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::SseSend {
            exchange,
            bytes,
            cancel,
        } => Box::new(ExchangeWriteOp::new(
            exchange,
            ExchangeWritePrep::SseBytes(bytes),
            ExchangeWriteKind::Unit,
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::UpgradeWs { exchange, cancel } => Box::new(ExchangeWriteOp::new(
            exchange,
            ExchangeWritePrep::UpgradeWs,
            ExchangeWriteKind::UpgradeWs,
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::WsReceive {
            ws,
            deadline,
            cancel,
        } => Box::new(WsReceiveOp {
            ws,
            deadline,
            cancel,
            pending_reply: None,
            result: None,
            on_done: Some(on_done),
        }),
        AsyncHttpWorkInner::WsSendText { ws, text, cancel } => {
            Box::new(WsWriteOp::new(ws, WsWritePrep::Text(text), cancel, on_done))
        }
        AsyncHttpWorkInner::WsSendBytes { ws, bytes, cancel } => Box::new(WsWriteOp::new(
            ws,
            WsWritePrep::Bytes(bytes),
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::WsPing { ws, bytes, cancel } => Box::new(WsWriteOp::new(
            ws,
            WsWritePrep::Ping(bytes),
            cancel,
            on_done,
        )),
        AsyncHttpWorkInner::WsClose {
            ws,
            code,
            reason,
            cancel,
        } => Box::new(WsWriteOp::new(
            ws,
            WsWritePrep::Close { code, reason },
            cancel,
            on_done,
        )),
    }
}

struct AcceptOp {
    listener: Arc<RealListenerInner>,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    upgrade_wake: Arc<AtomicBool>,
    result: Option<Result<AcceptedExchange, HttpServerErr>>,
    on_done: Option<DoneCallback>,
}

impl ReactorOp for AcceptOp {
    fn step(&mut self, _reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        if self.upgrade_wake.load(Ordering::Acquire) {
            self.result = Some(Err(HttpServerErr::TimedOut));
            return StepStatus::Done;
        }
        match self.listener.try_accept_nonblocking(&self.cancel) {
            AcceptStep::Accepted(ex) => {
                self.result = Some(Ok(AcceptedExchange {
                    inner: Some(ExchangeImpl::Real(Arc::new(Mutex::new(*ex)))),
                }));
                StepStatus::Done
            }
            AcceptStep::WouldBlock(fd) => {
                if now >= self.deadline {
                    self.result = Some(Err(HttpServerErr::TimedOut));
                    return StepStatus::Done;
                }
                StepStatus::Pending {
                    fd,
                    interest: Interest::READABLE,
                    deadline: Some(self.deadline),
                }
            }
            AcceptStep::Err(err) => {
                self.result = Some(Err(err));
                StepStatus::Done
            }
        }
    }

    fn listener_id(&self) -> Option<u64> {
        Some(self.listener.listener_id())
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
            || self.upgrade_wake.load(Ordering::Acquire)
            || self.listener.is_closed_or_draining()
    }

    fn finish_done(mut self: Box<Self>) {
        let res = self
            .result
            .take()
            .unwrap_or(Err(HttpServerErr::ConnectionClosed));
        deliver(&mut self.on_done, AsyncHttpDoneInner::Accepted(res));
    }

    fn finish_cancelled(mut self: Box<Self>) {
        deliver(
            &mut self.on_done,
            AsyncHttpDoneInner::Accepted(Err(HttpServerErr::ConnectionClosed)),
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeadMode {
    FullRequest,
    BodyReaderOnly,
}

enum HeadPhase {
    Init,
    TlsHandshake {
        deadline: Instant,
    },
    ReadHead {
        is_subsequent: bool,
        idle_deadline: Instant,
        header_deadline: Option<Instant>,
    },
    SendContinue {
        head: ParsedHead,
        written: usize,
        deadline: Instant,
    },
    ReadBody {
        head: ParsedHead,
        reader: BodyReadMode,
        body: Vec<u8>,
        deadline: Instant,
    },
    RejectWrite {
        err: HttpServerErr,
        written: usize,
        deadline: Instant,
    },
}

struct HeadAndBodyOp {
    exchange: Arc<Mutex<RealExchangeInner>>,
    started_at: Instant,
    cancel: Arc<AtomicBool>,
    drain: Option<Arc<AtomicBool>>,
    watching_drain: bool,
    mode: HeadMode,
    phase: HeadPhase,
    result_req: Option<Result<ParsedRequest, HttpServerErr>>,
    result_reader: Option<Result<Arc<Mutex<RealExchangeInner>>, HttpServerErr>>,
    on_done: Option<DoneCallback>,
}

impl HeadAndBodyOp {
    fn new(
        exchange: Arc<Mutex<RealExchangeInner>>,
        started_at: Instant,
        cancel: Arc<AtomicBool>,
        mode: HeadMode,
        on_done: DoneCallback,
    ) -> Self {
        let drain = exchange
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain_flag();
        Self {
            exchange,
            started_at,
            cancel,
            drain,
            watching_drain: false,
            mode,
            phase: HeadPhase::Init,
            result_req: None,
            result_reader: None,
            on_done: Some(on_done),
        }
    }

    fn set_err(&mut self, err: HttpServerErr) {
        match self.mode {
            HeadMode::FullRequest => self.result_req = Some(Err(err)),
            HeadMode::BodyReaderOnly => self.result_reader = Some(Err(err)),
        }
    }

    fn finish_head_parsed(
        &mut self,
        ex: &mut RealExchangeInner,
        head: ParsedHead,
        now: Instant,
    ) -> bool {
        if let BodyFraming::ContentLength(len) = head.framing
            && len > ex.max_body_bytes()
        {
            ex.enter_body_too_large(head, self.mode == HeadMode::FullRequest);
            self.set_err(HttpServerErr::BodyTooLarge(ex.max_body_bytes() as i64));
            return true;
        }
        if head.expect_continue {
            let deadline = now + ex.header_timeout();
            self.phase = HeadPhase::SendContinue {
                head,
                written: 0,
                deadline,
            };
            return false;
        }
        self.enter_after_continue(ex, head, now)
    }

    fn enter_after_continue(
        &mut self,
        ex: &mut RealExchangeInner,
        head: ParsedHead,
        now: Instant,
    ) -> bool {
        match self.mode {
            HeadMode::BodyReaderOnly => {
                ex.enter_reading_body(head);
                self.result_reader = Some(Ok(Arc::clone(&self.exchange)));
                true
            }
            HeadMode::FullRequest => {
                let reader = body_mode_from_framing(head.framing);
                let deadline = now + ex.body_timeout();
                self.phase = HeadPhase::ReadBody {
                    head,
                    reader,
                    body: Vec::new(),
                    deadline,
                };
                false
            }
        }
    }

    fn enter_reject(&mut self, ex: &RealExchangeInner, err: HttpServerErr, now: Instant) {
        let cap = Duration::from_millis(REJECT_WRITE_CAP_MS).min(ex.write_timeout());
        self.phase = HeadPhase::RejectWrite {
            err,
            written: 0,
            deadline: now + cap,
        };
    }

    fn step_init(&mut self, ex: &mut RealExchangeInner) -> Option<StepStatus> {
        match self.mode {
            HeadMode::FullRequest => match ex.begin_read_request() {
                Ok(Some(req)) => {
                    self.result_req = Some(Ok(req));
                    return Some(StepStatus::Done);
                }
                Ok(None) => {}
                Err(err) => {
                    self.set_err(err);
                    return Some(StepStatus::Done);
                }
            },
            HeadMode::BodyReaderOnly => match ex.begin_body_reader() {
                Ok(true) => {
                    self.result_reader = Some(Ok(Arc::clone(&self.exchange)));
                    return Some(StepStatus::Done);
                }
                Ok(false) => {}
                Err(err) => {
                    self.set_err(err);
                    return Some(StepStatus::Done);
                }
            },
        }
        if ex.needs_tls_handshake() {
            let deadline = self.started_at + ex.tls_handshake_timeout();
            self.phase = HeadPhase::TlsHandshake { deadline };
        } else {
            self.enter_read_head(ex);
        }
        None
    }

    fn enter_read_head(&mut self, ex: &mut RealExchangeInner) {
        ex.compact_buf();
        let is_subsequent = ex.requests_served() > 0;
        let idle_deadline = self.started_at + ex.idle_timeout();
        let header_deadline = (!is_subsequent).then(|| self.started_at + ex.header_timeout());
        self.phase = HeadPhase::ReadHead {
            is_subsequent,
            idle_deadline,
            header_deadline,
        };
    }
}

impl ReactorOp for HeadAndBodyOp {
    fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        let exchange = Arc::clone(&self.exchange);
        let mut ex = exchange.lock().unwrap_or_else(PoisonError::into_inner);
        let mut reads_done = 0usize;
        let mut body_steps = 0usize;

        loop {
            self.watching_drain = false;
            match &mut self.phase {
                HeadPhase::Init => {
                    if let Some(status) = self.step_init(&mut ex) {
                        return status;
                    }
                }
                HeadPhase::TlsHandshake { deadline } => {
                    let dl = *deadline;
                    if self.cancel.load(Ordering::Acquire) {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::ConnectionClosed);
                        return StepStatus::Done;
                    }
                    if now >= dl {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::TimedOut);
                        return StepStatus::Done;
                    }
                    match ex.step_tls_handshake() {
                        IoStep::Ready(()) => self.enter_read_head(&mut ex),
                        IoStep::Wait(interest) => {
                            let Some(fd) = ex.stream_fd() else {
                                self.set_err(HttpServerErr::ConnectionClosed);
                                return StepStatus::Done;
                            };
                            return StepStatus::Pending {
                                fd,
                                interest,
                                deadline: Some(dl),
                            };
                        }
                        IoStep::Yield => {
                            return StepStatus::Yield { deadline: Some(dl) };
                        }
                        IoStep::Closed => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(HttpServerErr::ConnectionClosed);
                            return StepStatus::Done;
                        }
                        IoStep::Err(err) => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(err);
                            return StepStatus::Done;
                        }
                    }
                }
                HeadPhase::ReadHead {
                    is_subsequent,
                    idle_deadline,
                    header_deadline,
                } => {
                    match ex.try_parse_buffered_head() {
                        HeadParseStep::Parsed(head) => {
                            if self.finish_head_parsed(&mut ex, head, now) {
                                return StepStatus::Done;
                            }
                            continue;
                        }
                        HeadParseStep::Reject(err) => {
                            self.enter_reject(&ex, err, now);
                            continue;
                        }
                        HeadParseStep::NeedMore => {}
                    }
                    let waiting_idle = *is_subsequent && !ex.has_buffered_bytes();
                    self.watching_drain = waiting_idle;
                    if self.cancel.load(Ordering::Acquire) || (waiting_idle && ex.is_draining()) {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::ConnectionClosed);
                        return StepStatus::Done;
                    }
                    let dl = if waiting_idle {
                        *idle_deadline
                    } else {
                        *header_deadline.get_or_insert_with(|| now + ex.header_timeout())
                    };
                    if now >= dl {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(if waiting_idle {
                            HttpServerErr::ConnectionClosed
                        } else {
                            HttpServerErr::TimedOut
                        });
                        return StepStatus::Done;
                    }
                    if reads_done >= READ_STEP_BUDGET {
                        return StepStatus::Yield { deadline: Some(dl) };
                    }
                    reads_done += 1;
                    match ex.step_read_into_buf() {
                        IoStep::Ready(0) | IoStep::Closed => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(HttpServerErr::ConnectionClosed);
                            return StepStatus::Done;
                        }
                        IoStep::Ready(_) => continue,
                        IoStep::Wait(interest) => {
                            let Some(fd) = ex.stream_fd() else {
                                self.set_err(HttpServerErr::ConnectionClosed);
                                return StepStatus::Done;
                            };
                            return StepStatus::Pending {
                                fd,
                                interest,
                                deadline: Some(dl),
                            };
                        }
                        IoStep::Yield => {
                            return StepStatus::Yield { deadline: Some(dl) };
                        }
                        IoStep::Err(err) => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(err);
                            return StepStatus::Done;
                        }
                    }
                }
                HeadPhase::SendContinue {
                    written, deadline, ..
                } => {
                    let dl = *deadline;
                    if self.cancel.load(Ordering::Acquire) || now >= dl {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::ConnectionClosed);
                        return StepStatus::Done;
                    }
                    match ex.step_write_slice(CONTINUE_WIRE, written) {
                        IoStep::Ready(()) => {
                            let prev = std::mem::replace(&mut self.phase, HeadPhase::Init);
                            let HeadPhase::SendContinue { head, .. } = prev else {
                                self.set_err(HttpServerErr::ConnectionClosed);
                                return StepStatus::Done;
                            };
                            if self.enter_after_continue(&mut ex, head, now) {
                                return StepStatus::Done;
                            }
                        }
                        IoStep::Wait(interest) => {
                            let Some(fd) = ex.stream_fd() else {
                                self.set_err(HttpServerErr::ConnectionClosed);
                                return StepStatus::Done;
                            };
                            return StepStatus::Pending {
                                fd,
                                interest,
                                deadline: Some(dl),
                            };
                        }
                        IoStep::Yield => return StepStatus::Yield { deadline: Some(dl) },
                        IoStep::Closed | IoStep::Err(_) => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(HttpServerErr::ConnectionClosed);
                            return StepStatus::Done;
                        }
                    }
                }
                HeadPhase::ReadBody {
                    reader,
                    body,
                    deadline,
                    ..
                } => {
                    let dl = *deadline;
                    if self.cancel.load(Ordering::Acquire) {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::ConnectionClosed);
                        return StepStatus::Done;
                    }
                    if now >= dl {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::TimedOut);
                        return StepStatus::Done;
                    }
                    if body_steps >= READ_STEP_BUDGET {
                        return StepStatus::Yield { deadline: Some(dl) };
                    }
                    body_steps += 1;
                    match ex.try_read_body_step(reader, 65_536) {
                        BodyStep::Chunk(bytes) => {
                            if body.len().saturating_add(bytes.len()) > ex.max_body_bytes() {
                                let prev = std::mem::replace(&mut self.phase, HeadPhase::Init);
                                if let HeadPhase::ReadBody { head, .. } = prev {
                                    ex.enter_body_too_large(head, true);
                                }
                                self.set_err(HttpServerErr::BodyTooLarge(
                                    ex.max_body_bytes() as i64
                                ));
                                return StepStatus::Done;
                            }
                            body.extend_from_slice(&bytes);
                            continue;
                        }
                        BodyStep::Eof => {
                            let prev = std::mem::replace(&mut self.phase, HeadPhase::Init);
                            let HeadPhase::ReadBody { head, body, .. } = prev else {
                                self.set_err(HttpServerErr::ConnectionClosed);
                                return StepStatus::Done;
                            };
                            let parsed = ex.finish_read_request(head, body);
                            self.result_req = Some(Ok(parsed));
                            return StepStatus::Done;
                        }
                        BodyStep::Err(HttpServerErr::BodyTooLarge(limit)) => {
                            let prev = std::mem::replace(&mut self.phase, HeadPhase::Init);
                            if let HeadPhase::ReadBody { head, .. } = prev {
                                ex.enter_body_too_large(head, true);
                            }
                            self.set_err(HttpServerErr::BodyTooLarge(limit));
                            return StepStatus::Done;
                        }
                        BodyStep::Err(HttpServerErr::ProtocolError(reason)) => {
                            self.enter_reject(&ex, HttpServerErr::ProtocolError(reason), now);
                            continue;
                        }
                        BodyStep::Err(err) => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(err);
                            return StepStatus::Done;
                        }
                        BodyStep::NeedMore => {}
                    }
                    if self.cancel.load(Ordering::Acquire) {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::ConnectionClosed);
                        return StepStatus::Done;
                    }
                    if now >= dl {
                        close_exchange_with_reg(&mut ex, reg);
                        self.set_err(HttpServerErr::TimedOut);
                        return StepStatus::Done;
                    }
                    if reads_done >= READ_STEP_BUDGET {
                        return StepStatus::Yield { deadline: Some(dl) };
                    }
                    reads_done += 1;
                    match ex.step_read_into_buf() {
                        IoStep::Ready(0) | IoStep::Closed => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(HttpServerErr::ConnectionClosed);
                            return StepStatus::Done;
                        }
                        IoStep::Ready(_) => continue,
                        IoStep::Wait(interest) => {
                            let Some(fd) = ex.stream_fd() else {
                                self.set_err(HttpServerErr::ConnectionClosed);
                                return StepStatus::Done;
                            };
                            return StepStatus::Pending {
                                fd,
                                interest,
                                deadline: Some(dl),
                            };
                        }
                        IoStep::Yield => return StepStatus::Yield { deadline: Some(dl) },
                        IoStep::Err(err) => {
                            close_exchange_with_reg(&mut ex, reg);
                            self.set_err(err);
                            return StepStatus::Done;
                        }
                    }
                }
                HeadPhase::RejectWrite {
                    written, deadline, ..
                } => {
                    let dl = *deadline;
                    let finished = self.cancel.load(Ordering::Acquire)
                        || now >= dl
                        || match ex.step_write_slice(BAD_REQUEST_WIRE, written) {
                            IoStep::Ready(()) | IoStep::Closed | IoStep::Err(_) => true,
                            IoStep::Wait(interest) => {
                                if let Some(fd) = ex.stream_fd() {
                                    return StepStatus::Pending {
                                        fd,
                                        interest,
                                        deadline: Some(dl),
                                    };
                                }
                                true
                            }
                            IoStep::Yield => {
                                return StepStatus::Yield { deadline: Some(dl) };
                            }
                        };
                    if finished {
                        close_exchange_with_reg(&mut ex, reg);
                        let prev = std::mem::replace(&mut self.phase, HeadPhase::Init);
                        let err = match prev {
                            HeadPhase::RejectWrite { err, .. } => err,
                            _ => HttpServerErr::ConnectionClosed,
                        };
                        self.set_err(err);
                        return StepStatus::Done;
                    }
                }
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
            || (self.watching_drain
                && self
                    .drain
                    .as_ref()
                    .is_some_and(|d| d.load(Ordering::Acquire)))
    }

    fn finish_done(mut self: Box<Self>) {
        match self.mode {
            HeadMode::FullRequest => {
                let res = self
                    .result_req
                    .take()
                    .unwrap_or(Err(HttpServerErr::ConnectionClosed));
                deliver(&mut self.on_done, AsyncHttpDoneInner::Request(res));
            }
            HeadMode::BodyReaderOnly => {
                let res = self
                    .result_reader
                    .take()
                    .unwrap_or(Err(HttpServerErr::ConnectionClosed));
                deliver(&mut self.on_done, AsyncHttpDoneInner::BodyReaderOpened(res));
            }
        }
    }

    fn finish_cancelled(mut self: Box<Self>) {
        self.exchange
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .close_stream();
        match self.mode {
            HeadMode::FullRequest => deliver(
                &mut self.on_done,
                AsyncHttpDoneInner::Request(Err(HttpServerErr::ConnectionClosed)),
            ),
            HeadMode::BodyReaderOnly => deliver(
                &mut self.on_done,
                AsyncHttpDoneInner::BodyReaderOpened(Err(HttpServerErr::ConnectionClosed)),
            ),
        }
    }
}

struct BodyReaderNextOp {
    exchange: Arc<Mutex<RealExchangeInner>>,
    max_bytes: usize,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    result: Option<Result<Option<Vec<u8>>, HttpServerErr>>,
    on_done: Option<DoneCallback>,
}

impl ReactorOp for BodyReaderNextOp {
    fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        let mut ex = self.exchange.lock().unwrap_or_else(PoisonError::into_inner);
        let mut reads_done = 0usize;

        loop {
            match ex.try_next_body_chunk_buffered(self.max_bytes) {
                BodyStep::Chunk(bytes) => {
                    self.result = Some(Ok(Some(bytes)));
                    return StepStatus::Done;
                }
                BodyStep::Eof => {
                    self.result = Some(Ok(None));
                    return StepStatus::Done;
                }
                BodyStep::Err(err) => {
                    if !matches!(err, HttpServerErr::BodyTooLarge(_)) {
                        close_exchange_with_reg(&mut ex, reg);
                    }
                    self.result = Some(Err(err));
                    return StepStatus::Done;
                }
                BodyStep::NeedMore => {}
            }
            if self.cancel.load(Ordering::Acquire) {
                close_exchange_with_reg(&mut ex, reg);
                self.result = Some(Err(HttpServerErr::ConnectionClosed));
                return StepStatus::Done;
            }
            if now >= self.deadline {
                self.result = Some(Err(HttpServerErr::TimedOut));
                return StepStatus::Done;
            }
            if reads_done >= READ_STEP_BUDGET {
                return StepStatus::Yield {
                    deadline: Some(self.deadline),
                };
            }
            reads_done += 1;
            match ex.step_read_into_buf() {
                IoStep::Ready(0) | IoStep::Closed => {
                    close_exchange_with_reg(&mut ex, reg);
                    self.result = Some(Err(HttpServerErr::ConnectionClosed));
                    return StepStatus::Done;
                }
                IoStep::Ready(_) => continue,
                IoStep::Wait(interest) => {
                    let Some(fd) = ex.stream_fd() else {
                        self.result = Some(Err(HttpServerErr::ConnectionClosed));
                        return StepStatus::Done;
                    };
                    return StepStatus::Pending {
                        fd,
                        interest,
                        deadline: Some(self.deadline),
                    };
                }
                IoStep::Yield => {
                    return StepStatus::Yield {
                        deadline: Some(self.deadline),
                    };
                }
                IoStep::Err(err) => {
                    close_exchange_with_reg(&mut ex, reg);
                    self.result = Some(Err(err));
                    return StepStatus::Done;
                }
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn finish_done(mut self: Box<Self>) {
        let res = self
            .result
            .take()
            .unwrap_or(Err(HttpServerErr::ConnectionClosed));
        deliver(&mut self.on_done, AsyncHttpDoneInner::Chunk(res));
    }

    fn finish_cancelled(mut self: Box<Self>) {
        self.exchange
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .close_stream();
        deliver(
            &mut self.on_done,
            AsyncHttpDoneInner::Chunk(Err(HttpServerErr::ConnectionClosed)),
        );
    }
}

#[derive(Clone, Copy)]
enum ExchangeWriteKind {
    Unit,
    StartStream,
    StartSse,
    UpgradeWs,
}

impl ExchangeWriteKind {
    fn into_err(self, err: HttpServerErr) -> AsyncHttpDoneInner {
        match self {
            Self::Unit => AsyncHttpDoneInner::Unit(Err(err)),
            Self::StartStream => AsyncHttpDoneInner::StreamStarted(Err(err)),
            Self::StartSse => AsyncHttpDoneInner::SseStarted(Err(err)),
            Self::UpgradeWs => AsyncHttpDoneInner::WsUpgraded(Err(err)),
        }
    }
}

enum ExchangeWritePrep {
    Response {
        status: i64,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    StartStream {
        status: i64,
        headers: Vec<(String, String)>,
    },
    StreamChunk(Vec<u8>),
    FinishStream,
    StartSse(Vec<(String, String)>),
    SseBytes(Vec<u8>),
    UpgradeWs,
}

enum ExchangeWriteState {
    Prepare(ExchangeWritePrep),
    Writing {
        prepared: PreparedExchangeWrite,
        written: usize,
        deadline: Instant,
    },
    Finished,
}

struct ExchangeWriteOp {
    exchange: Arc<Mutex<RealExchangeInner>>,
    state: ExchangeWriteState,
    kind: ExchangeWriteKind,
    cancel: Arc<AtomicBool>,
    done_inner: Option<AsyncHttpDoneInner>,
    on_done: Option<DoneCallback>,
}

impl ExchangeWriteOp {
    fn new(
        exchange: Arc<Mutex<RealExchangeInner>>,
        prep: ExchangeWritePrep,
        kind: ExchangeWriteKind,
        cancel: Arc<AtomicBool>,
        on_done: DoneCallback,
    ) -> Self {
        Self {
            exchange,
            state: ExchangeWriteState::Prepare(prep),
            kind,
            cancel,
            done_inner: None,
            on_done: Some(on_done),
        }
    }

    fn finish_complete(
        &mut self,
        ex: &mut RealExchangeInner,
        reg: &mut OpReg<'_>,
        post: ExchangeWritePost,
    ) {
        let closes_socket = matches!(
            post,
            ExchangeWritePost::Response { keep_alive: false }
                | ExchangeWritePost::FinishStream { keep_alive: false }
        );
        if closes_socket && let Some(fd) = ex.stream_fd() {
            reg.will_close_fd(fd);
        }
        let inner = match ex.complete_exchange_write(post) {
            Ok(ExchangeWriteComplete::Unit) => match self.kind {
                ExchangeWriteKind::Unit => AsyncHttpDoneInner::Unit(Ok(())),
                ExchangeWriteKind::StartStream => {
                    AsyncHttpDoneInner::StreamStarted(Ok(Arc::clone(&self.exchange)))
                }
                ExchangeWriteKind::StartSse => {
                    AsyncHttpDoneInner::SseStarted(Ok(Arc::clone(&self.exchange)))
                }
                ExchangeWriteKind::UpgradeWs => {
                    AsyncHttpDoneInner::WsUpgraded(Err(HttpServerErr::ConnectionClosed))
                }
            },
            Ok(ExchangeWriteComplete::WsUpgraded(ws)) => {
                AsyncHttpDoneInner::WsUpgraded(Ok(Arc::new(Mutex::new(ws))))
            }
            Err(err) => self.kind.into_err(err),
        };
        self.done_inner = Some(inner);
        self.state = ExchangeWriteState::Finished;
    }
}

impl ReactorOp for ExchangeWriteOp {
    fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        let exchange = Arc::clone(&self.exchange);
        let mut ex = exchange.lock().unwrap_or_else(PoisonError::into_inner);

        if matches!(self.state, ExchangeWriteState::Prepare(_)) {
            if self.cancel.load(Ordering::Acquire) {
                close_exchange_with_reg(&mut ex, reg);
                self.done_inner = Some(self.kind.into_err(HttpServerErr::ConnectionClosed));
                self.state = ExchangeWriteState::Finished;
                return StepStatus::Done;
            }
            let prev = std::mem::replace(&mut self.state, ExchangeWriteState::Finished);
            let ExchangeWriteState::Prepare(prep) = prev else {
                self.done_inner = Some(self.kind.into_err(HttpServerErr::ConnectionClosed));
                return StepStatus::Done;
            };
            let prepared = match prep {
                ExchangeWritePrep::Response {
                    status,
                    headers,
                    body,
                } => ex.prepare_write_response(status, &headers, &body),
                ExchangeWritePrep::StartStream { status, headers } => {
                    ex.prepare_start_stream(status, &headers)
                }
                ExchangeWritePrep::StreamChunk(bytes) => ex.prepare_write_stream_chunk(&bytes),
                ExchangeWritePrep::FinishStream => ex.prepare_finish_stream(),
                ExchangeWritePrep::StartSse(headers) => ex.prepare_start_sse(&headers),
                ExchangeWritePrep::SseBytes(bytes) => ex.prepare_write_sse_bytes(bytes),
                ExchangeWritePrep::UpgradeWs => ex.prepare_upgrade_ws(),
            };
            let prepared = match prepared {
                Ok(p) => p,
                Err(err) => {
                    self.done_inner = Some(self.kind.into_err(err));
                    return StepStatus::Done;
                }
            };
            if prepared.bytes.is_empty() {
                self.finish_complete(&mut ex, reg, prepared.post);
                return StepStatus::Done;
            }
            let deadline = now + ex.write_timeout();
            self.state = ExchangeWriteState::Writing {
                prepared,
                written: 0,
                deadline,
            };
        }

        let ExchangeWriteState::Writing {
            prepared,
            written,
            deadline,
        } = &mut self.state
        else {
            return StepStatus::Done;
        };
        let dl = *deadline;
        if self.cancel.load(Ordering::Acquire) {
            close_exchange_with_reg(&mut ex, reg);
            self.done_inner = Some(self.kind.into_err(HttpServerErr::ConnectionClosed));
            self.state = ExchangeWriteState::Finished;
            return StepStatus::Done;
        }
        if now >= dl {
            close_exchange_with_reg(&mut ex, reg);
            self.done_inner = Some(self.kind.into_err(HttpServerErr::TimedOut));
            self.state = ExchangeWriteState::Finished;
            return StepStatus::Done;
        }
        match ex.step_write_slice(&prepared.bytes, written) {
            IoStep::Ready(()) => {
                let prev = std::mem::replace(&mut self.state, ExchangeWriteState::Finished);
                let ExchangeWriteState::Writing { prepared, .. } = prev else {
                    self.done_inner = Some(self.kind.into_err(HttpServerErr::ConnectionClosed));
                    return StepStatus::Done;
                };
                self.finish_complete(&mut ex, reg, prepared.post);
                StepStatus::Done
            }
            IoStep::Wait(interest) => {
                let Some(fd) = ex.stream_fd() else {
                    self.done_inner = Some(self.kind.into_err(HttpServerErr::ConnectionClosed));
                    self.state = ExchangeWriteState::Finished;
                    return StepStatus::Done;
                };
                StepStatus::Pending {
                    fd,
                    interest,
                    deadline: Some(dl),
                }
            }
            IoStep::Yield => StepStatus::Yield { deadline: Some(dl) },
            IoStep::Closed => {
                close_exchange_with_reg(&mut ex, reg);
                self.done_inner = Some(self.kind.into_err(HttpServerErr::ConnectionClosed));
                self.state = ExchangeWriteState::Finished;
                StepStatus::Done
            }
            IoStep::Err(err) => {
                close_exchange_with_reg(&mut ex, reg);
                self.done_inner = Some(self.kind.into_err(err));
                self.state = ExchangeWriteState::Finished;
                StepStatus::Done
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn finish_done(mut self: Box<Self>) {
        let inner = self
            .done_inner
            .take()
            .unwrap_or_else(|| self.kind.into_err(HttpServerErr::ConnectionClosed));
        deliver(&mut self.on_done, inner);
    }

    fn finish_cancelled(mut self: Box<Self>) {
        if matches!(self.state, ExchangeWriteState::Writing { .. }) {
            self.exchange
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .close_stream();
        }
        deliver(
            &mut self.on_done,
            self.kind.into_err(HttpServerErr::ConnectionClosed),
        );
    }
}

struct PendingWsReply {
    bytes: Vec<u8>,
    written: usize,
    deadline: Instant,
    close_result: Option<Result<WsMsg, HttpServerErr>>,
}

struct WsReceiveOp {
    ws: Arc<Mutex<RealWsInner>>,
    deadline: Instant,
    cancel: Arc<AtomicBool>,
    pending_reply: Option<PendingWsReply>,
    result: Option<Result<WsMsg, HttpServerErr>>,
    on_done: Option<DoneCallback>,
}

impl ReactorOp for WsReceiveOp {
    fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        let mut ws = self.ws.lock().unwrap_or_else(PoisonError::into_inner);
        let mut reads_done = 0usize;
        let mut frame_steps = 0usize;

        loop {
            if let Some(reply) = &mut self.pending_reply {
                let dl = reply.deadline;
                if self.cancel.load(Ordering::Acquire) || now >= dl {
                    let close_res = self.pending_reply.take().and_then(|r| r.close_result);
                    close_ws_with_reg(&mut ws, reg);
                    self.result = Some(close_res.unwrap_or_else(|| {
                        Err(if now >= dl {
                            HttpServerErr::TimedOut
                        } else {
                            HttpServerErr::ConnectionClosed
                        })
                    }));
                    return StepStatus::Done;
                }
                match ws.step_write_slice(&reply.bytes, &mut reply.written) {
                    IoStep::Ready(()) => {
                        let done_reply = self.pending_reply.take();
                        if let Some(res) = done_reply.and_then(|r| r.close_result) {
                            close_ws_with_reg(&mut ws, reg);
                            self.result = Some(res);
                            return StepStatus::Done;
                        }
                        continue;
                    }
                    IoStep::Wait(interest) => {
                        let Some(fd) = ws.stream_fd() else {
                            let close_res = self.pending_reply.take().and_then(|r| r.close_result);
                            self.result =
                                Some(close_res.unwrap_or(Err(HttpServerErr::ConnectionClosed)));
                            return StepStatus::Done;
                        };
                        return StepStatus::Pending {
                            fd,
                            interest,
                            deadline: Some(dl),
                        };
                    }
                    IoStep::Yield => return StepStatus::Yield { deadline: Some(dl) },
                    IoStep::Closed | IoStep::Err(_) => {
                        let close_res = self.pending_reply.take().and_then(|r| r.close_result);
                        close_ws_with_reg(&mut ws, reg);
                        self.result =
                            Some(close_res.unwrap_or(Err(HttpServerErr::ConnectionClosed)));
                        return StepStatus::Done;
                    }
                }
            }

            if ws.is_closed() {
                self.result = Some(Err(HttpServerErr::ConnectionClosed));
                return StepStatus::Done;
            }
            if self.cancel.load(Ordering::Acquire) {
                self.result = Some(Err(HttpServerErr::ConnectionClosed));
                return StepStatus::Done;
            }
            if now >= self.deadline {
                self.result = Some(Err(HttpServerErr::TimedOut));
                return StepStatus::Done;
            }
            if frame_steps >= READ_STEP_BUDGET {
                return StepStatus::Yield {
                    deadline: Some(self.deadline),
                };
            }
            if let Some(step) = ws.step_framer() {
                frame_steps += 1;
                match step {
                    Step::Nothing | Step::Pong => continue,
                    Step::Ping(payload) => {
                        let pong = websocket::frame(PONG, &payload);
                        self.pending_reply = Some(PendingWsReply {
                            bytes: pong,
                            written: 0,
                            deadline: self.deadline.min(now + ws.write_timeout()),
                            close_result: None,
                        });
                        continue;
                    }
                    Step::Message { payload, is_binary } => {
                        let msg = if is_binary {
                            Ok(WsMsg::Bytes(payload))
                        } else {
                            String::from_utf8(payload).map(WsMsg::Text).map_err(|_| {
                                HttpServerErr::ProtocolError("invalid UTF-8 WebSocket text".into())
                            })
                        };
                        self.result = Some(msg);
                        return StepStatus::Done;
                    }
                    Step::Close {
                        reply_code,
                        hook_code,
                        reason,
                        protocol_error,
                    } => {
                        let close_res = if protocol_error {
                            Err(HttpServerErr::ProtocolError(format!(
                                "websocket protocol error ({reply_code})"
                            )))
                        } else {
                            Ok(WsMsg::Closed(i64::from(hook_code), reason))
                        };
                        self.pending_reply = Some(PendingWsReply {
                            bytes: websocket::close_frame(reply_code),
                            written: 0,
                            deadline: self.deadline.min(now + ws.write_timeout()),
                            close_result: Some(close_res),
                        });
                        continue;
                    }
                }
            }
            if self.cancel.load(Ordering::Acquire) {
                self.result = Some(Err(HttpServerErr::ConnectionClosed));
                return StepStatus::Done;
            }
            if now >= self.deadline {
                self.result = Some(Err(HttpServerErr::TimedOut));
                return StepStatus::Done;
            }
            if reads_done >= READ_STEP_BUDGET {
                return StepStatus::Yield {
                    deadline: Some(self.deadline),
                };
            }
            reads_done += 1;
            match ws.step_read_into_buf() {
                IoStep::Ready(0) | IoStep::Closed | IoStep::Err(_) => {
                    close_ws_with_reg(&mut ws, reg);
                    self.result = Some(Err(HttpServerErr::ConnectionClosed));
                    return StepStatus::Done;
                }
                IoStep::Ready(_) => continue,
                IoStep::Wait(interest) => {
                    let Some(fd) = ws.stream_fd() else {
                        self.result = Some(Err(HttpServerErr::ConnectionClosed));
                        return StepStatus::Done;
                    };
                    return StepStatus::Pending {
                        fd,
                        interest,
                        deadline: Some(self.deadline),
                    };
                }
                IoStep::Yield => {
                    return StepStatus::Yield {
                        deadline: Some(self.deadline),
                    };
                }
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn finish_done(mut self: Box<Self>) {
        let res = self
            .result
            .take()
            .unwrap_or(Err(HttpServerErr::ConnectionClosed));
        deliver(&mut self.on_done, AsyncHttpDoneInner::WsMessage(res));
    }

    fn finish_cancelled(mut self: Box<Self>) {
        deliver(
            &mut self.on_done,
            AsyncHttpDoneInner::WsMessage(Err(HttpServerErr::ConnectionClosed)),
        );
    }
}

enum WsWritePrep {
    Text(String),
    Bytes(Vec<u8>),
    Ping(Vec<u8>),
    Close { code: i64, reason: String },
}

enum WsWriteState {
    Prepare(WsWritePrep),
    Writing {
        prepared: PreparedWsWrite,
        written: usize,
        deadline: Instant,
    },
    Finished,
}

struct WsWriteOp {
    ws: Arc<Mutex<RealWsInner>>,
    state: WsWriteState,
    cancel: Arc<AtomicBool>,
    result: Option<Result<(), HttpServerErr>>,
    on_done: Option<DoneCallback>,
}

impl WsWriteOp {
    fn new(
        ws: Arc<Mutex<RealWsInner>>,
        prep: WsWritePrep,
        cancel: Arc<AtomicBool>,
        on_done: DoneCallback,
    ) -> Self {
        Self {
            ws,
            state: WsWriteState::Prepare(prep),
            cancel,
            result: None,
            on_done: Some(on_done),
        }
    }
}

impl ReactorOp for WsWriteOp {
    fn step(&mut self, reg: &mut OpReg<'_>, now: Instant) -> StepStatus {
        let mut ws = self.ws.lock().unwrap_or_else(PoisonError::into_inner);

        if matches!(self.state, WsWriteState::Prepare(_)) {
            if self.cancel.load(Ordering::Acquire) {
                close_ws_with_reg(&mut ws, reg);
                self.result = Some(Err(HttpServerErr::ConnectionClosed));
                self.state = WsWriteState::Finished;
                return StepStatus::Done;
            }
            let prev = std::mem::replace(&mut self.state, WsWriteState::Finished);
            let WsWriteState::Prepare(prep) = prev else {
                self.result = Some(Err(HttpServerErr::ConnectionClosed));
                return StepStatus::Done;
            };
            let prepared = match prep {
                WsWritePrep::Text(text) => ws.prepare_send_text(&text).map(Some),
                WsWritePrep::Bytes(bytes) => ws.prepare_send_bytes(&bytes).map(Some),
                WsWritePrep::Ping(bytes) => ws.prepare_send_ping(&bytes).map(Some),
                WsWritePrep::Close { code, reason } => ws.prepare_send_close(code, &reason),
            };
            match prepared {
                Ok(Some(prepared)) => {
                    let deadline = now + ws.write_timeout();
                    self.state = WsWriteState::Writing {
                        prepared,
                        written: 0,
                        deadline,
                    };
                }
                Ok(None) => {
                    self.result = Some(Ok(()));
                    return StepStatus::Done;
                }
                Err(err) => {
                    self.result = Some(Err(err));
                    return StepStatus::Done;
                }
            }
        }

        let WsWriteState::Writing {
            prepared,
            written,
            deadline,
        } = &mut self.state
        else {
            return StepStatus::Done;
        };
        let dl = *deadline;
        let close_after = prepared.close_after;
        if self.cancel.load(Ordering::Acquire) {
            close_ws_with_reg(&mut ws, reg);
            self.result = Some(Err(HttpServerErr::ConnectionClosed));
            self.state = WsWriteState::Finished;
            return StepStatus::Done;
        }
        if now >= dl {
            close_ws_with_reg(&mut ws, reg);
            self.result = Some(Err(HttpServerErr::TimedOut));
            self.state = WsWriteState::Finished;
            return StepStatus::Done;
        }
        match ws.step_write_slice(&prepared.bytes, written) {
            IoStep::Ready(()) => {
                if close_after {
                    close_ws_with_reg(&mut ws, reg);
                }
                self.result = Some(Ok(()));
                self.state = WsWriteState::Finished;
                StepStatus::Done
            }
            IoStep::Wait(interest) => {
                let Some(fd) = ws.stream_fd() else {
                    self.result = Some(Err(HttpServerErr::ConnectionClosed));
                    self.state = WsWriteState::Finished;
                    return StepStatus::Done;
                };
                StepStatus::Pending {
                    fd,
                    interest,
                    deadline: Some(dl),
                }
            }
            IoStep::Yield => StepStatus::Yield { deadline: Some(dl) },
            IoStep::Closed => {
                close_ws_with_reg(&mut ws, reg);
                self.result = Some(Err(HttpServerErr::ConnectionClosed));
                self.state = WsWriteState::Finished;
                StepStatus::Done
            }
            IoStep::Err(err) => {
                close_ws_with_reg(&mut ws, reg);
                self.result = Some(Err(err));
                self.state = WsWriteState::Finished;
                StepStatus::Done
            }
        }
    }

    fn should_wake_on_control(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn finish_done(mut self: Box<Self>) {
        let res = self
            .result
            .take()
            .unwrap_or(Err(HttpServerErr::ConnectionClosed));
        deliver(&mut self.on_done, AsyncHttpDoneInner::Unit(res));
    }

    fn finish_cancelled(mut self: Box<Self>) {
        if matches!(self.state, WsWriteState::Writing { .. }) {
            self.ws
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .close_transport();
        }
        deliver(
            &mut self.on_done,
            AsyncHttpDoneInner::Unit(Err(HttpServerErr::ConnectionClosed)),
        );
    }
}
