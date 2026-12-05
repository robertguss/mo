use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn flag() -> &'static Arc<AtomicBool> {
    STOP_FLAG.get_or_init(|| Arc::new(AtomicBool::new(false)))
}

pub fn install_signal_handlers() -> std::io::Result<()> {
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
    let res = INSTALLED.get_or_init(|| {
        #[cfg(unix)]
        {
            let f = Arc::clone(flag());
            signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&f))
                .map_err(|e| e.to_string())?;
            signal_hook::flag::register(signal_hook::consts::SIGINT, f)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    });
    match res {
        Ok(()) => Ok(()),
        Err(msg) => Err(std::io::Error::other(msg.clone())),
    }
}

#[must_use]
pub fn is_signalled() -> bool {
    flag().load(Ordering::Relaxed)
}

pub fn reset_signal() {
    flag().store(false, Ordering::Relaxed);
}
