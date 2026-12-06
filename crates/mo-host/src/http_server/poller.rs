#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, Timespec, poll};
#[cfg(unix)]
use rustix::fs::{OFlags, fcntl_setfl};
#[cfg(unix)]
use rustix::io::{FdFlags, fcntl_setfd, read, write};
#[cfg(unix)]
use rustix::pipe::pipe;

#[derive(Clone, Default)]
pub(crate) struct ActivePollCounter {
    inner: Arc<(Mutex<u32>, Condvar)>,
}

impl ActivePollCounter {
    pub(crate) fn acquire(&self) -> ActivePollGuard {
        let mut count = self.inner.0.lock().unwrap_or_else(PoisonError::into_inner);
        *count += 1;
        ActivePollGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    pub(crate) fn wait_zero(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut count = self.inner.0.lock().unwrap_or_else(PoisonError::into_inner);
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = deadline.saturating_duration_since(now);
            let (next, _) = self
                .inner
                .1
                .wait_timeout(count, wait)
                .unwrap_or_else(PoisonError::into_inner);
            count = next;
        }
    }
}

pub(crate) struct ActivePollGuard {
    inner: Arc<(Mutex<u32>, Condvar)>,
}

impl Drop for ActivePollGuard {
    fn drop(&mut self) {
        let mut count = self.inner.0.lock().unwrap_or_else(PoisonError::into_inner);
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.inner.1.notify_all();
        }
    }
}

#[cfg(unix)]
pub(crate) struct HttpPollSpec {
    pub(crate) fd: OwnedFd,
    pub(crate) deadline: Instant,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) drain: Option<Arc<AtomicBool>>,
    pub(crate) closed: Option<Arc<AtomicBool>>,
    pub(crate) _active: Option<ActivePollGuard>,
}

#[cfg(unix)]
struct ParkedHttpJob {
    spec: HttpPollSpec,
    dispatch: Box<dyn FnOnce() + Send + 'static>,
}

#[cfg(unix)]
pub(crate) struct HttpPoller {
    tx: Option<mpsc::Sender<ParkedHttpJob>>,
    wake_tx: Arc<OwnedFd>,
    handle: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl HttpPoller {
    pub(crate) fn new() -> Option<Self> {
        let (wake_rx, wake_tx) = pipe().ok()?;
        let _ = fcntl_setfd(&wake_rx, FdFlags::CLOEXEC);
        let _ = fcntl_setfd(&wake_tx, FdFlags::CLOEXEC);
        let _ = fcntl_setfl(&wake_rx, OFlags::NONBLOCK);
        let _ = fcntl_setfl(&wake_tx, OFlags::NONBLOCK);
        let wake_tx = Arc::new(wake_tx);
        let (tx, rx) = mpsc::channel::<ParkedHttpJob>();
        let handle = thread::Builder::new()
            .name("mo-http-poller".to_string())
            .spawn(move || poller_loop(rx, wake_rx))
            .ok()?;
        Some(Self {
            tx: Some(tx),
            wake_tx,
            handle: Some(handle),
        })
    }

    pub(crate) fn waker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let wake_tx = Arc::clone(&self.wake_tx);
        Arc::new(move || {
            let _ = write(&*wake_tx, &[1u8]);
        })
    }

    pub(crate) fn park<F>(&self, spec: HttpPollSpec, dispatch: F) -> Result<(), F>
    where
        F: FnOnce() + Send + 'static,
    {
        let Some(tx) = &self.tx else {
            return Err(dispatch);
        };
        let holder = Arc::new(Mutex::new(Some(dispatch)));
        let inner_holder = Arc::clone(&holder);
        let job = ParkedHttpJob {
            spec,
            dispatch: Box::new(move || {
                if let Some(f) = inner_holder
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                {
                    f();
                }
            }),
        };
        if tx.send(job).is_ok() {
            let _ = write(&*self.wake_tx, &[1u8]);
            return Ok(());
        }
        #[expect(
            clippy::expect_used,
            reason = "dispatch closure remains in holder when channel send fails"
        )]
        let recovered = holder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .expect("unsent poller job");
        Err(recovered)
    }
}

#[cfg(unix)]
impl Drop for HttpPoller {
    fn drop(&mut self) {
        self.tx.take();
        let _ = write(&*self.wake_tx, &[1u8]);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(unix)]
fn job_should_wake(spec: &HttpPollSpec, now: Instant) -> bool {
    now >= spec.deadline
        || spec.cancel.load(Ordering::Acquire)
        || spec
            .drain
            .as_ref()
            .is_some_and(|d| d.load(Ordering::Acquire))
        || spec
            .closed
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
}

#[cfg(unix)]
fn drain_wake_pipe(wake_rx: &OwnedFd) {
    let mut scratch = [0u8; 64];
    while read(wake_rx, &mut scratch).is_ok_and(|n| n > 0) {}
}

#[cfg(unix)]
fn poller_loop(rx: mpsc::Receiver<ParkedHttpJob>, wake_rx: OwnedFd) {
    let mut parked: Vec<ParkedHttpJob> = Vec::new();
    loop {
        if parked.is_empty() {
            match rx.recv() {
                Ok(first) => parked.push(first),
                Err(_) => break,
            }
        }
        while let Ok(job) = rx.try_recv() {
            parked.push(job);
        }

        let now = Instant::now();
        let mut i = 0;
        while i < parked.len() {
            if job_should_wake(&parked[i].spec, now) {
                let job = parked.swap_remove(i);
                drop(job.spec);
                (job.dispatch)();
            } else {
                i += 1;
            }
        }
        if parked.is_empty() {
            continue;
        }

        let mut min_rem = Duration::from_millis(20);
        for job in &parked {
            let rem = job.spec.deadline.saturating_duration_since(now);
            if rem < min_rem {
                min_rem = rem;
            }
        }
        let ts = Timespec {
            tv_sec: i64::try_from(min_rem.as_secs()).unwrap_or(0),
            tv_nsec: i64::from(min_rem.subsec_nanos()),
        };

        let ready_flags = {
            let mut pfds = Vec::with_capacity(1 + parked.len());
            pfds.push(PollFd::new(&wake_rx, PollFlags::IN));
            for job in &parked {
                pfds.push(PollFd::new(&job.spec.fd, PollFlags::IN));
            }
            let _ = poll(&mut pfds, Some(&ts));
            let woke_pipe = !pfds[0].revents().is_empty();
            let flags: Vec<bool> = pfds[1..].iter().map(|p| !p.revents().is_empty()).collect();
            (woke_pipe, flags)
        };

        if ready_flags.0 {
            drain_wake_pipe(&wake_rx);
        }

        let after = Instant::now();
        for idx in (0..parked.len()).rev() {
            if ready_flags.1[idx] || job_should_wake(&parked[idx].spec, after) {
                let job = parked.swap_remove(idx);
                drop(job.spec);
                (job.dispatch)();
            }
        }
    }
    for job in parked {
        drop(job.spec);
        (job.dispatch)();
    }
}
