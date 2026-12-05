use std::io;
use std::process::{Child, ExitStatus};

#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
pub(crate) fn wait_for_exit(
    child: &mut Child,
    timeout: Duration,
) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(None)
}

pub(crate) fn stop_server(child: &mut Child) -> io::Result<ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }

    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};

        if kill_process(Pid::from_child(child), Signal::TERM).is_ok()
            && let Some(status) = wait_for_exit(child, Duration::from_secs(2))?
        {
            return Ok(status);
        }
    }

    child.kill()?;
    child.wait()
}
