//! Private, atomic publication of completed flight recordings.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Replace the destination only after the new recording is ready.
pub fn write_recording(path: &Path, bytes: &[u8]) -> io::Result<()> {
    publish(path, |file| file.write_all(bytes))
}

fn publish(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| io::Error::other("cannot name temporary recording"))?;
    let tmp = path.with_file_name(format!(".mo-trace-{:032x}.tmp", u128::from_ne_bytes(nonce)));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (move || {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        write(&mut file)?;
        file.sync_all()
    })()
    .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_write_preserves_existing_recording() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("mo-trace-replace-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let path = dir.join("recording");
        write_recording(&path, b"original")?;
        let err = publish(&path, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("write failed"))
        });
        assert!(err.is_err());
        assert_eq!(fs::read(&path)?, b"original");
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        write_recording(&path, b"replacement")?;
        assert_eq!(fs::read(&path)?, b"replacement");
        fs::remove_dir_all(dir)
    }

    #[test]
    fn overlapping_writes_only_publish_completed_recordings() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("mo-trace-overlap-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let path = dir.join("recording");
        write_recording(&path, b"original")?;
        publish(&path, |first| {
            first.write_all(b"one")?;
            assert_eq!(fs::read(&path)?, b"original");
            write_recording(&path, b"second")?;
            assert_eq!(fs::read(&path)?, b"second");
            first.write_all(b"-complete")
        })?;
        assert_eq!(fs::read(&path)?, b"one-complete");
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(dir)
    }
}
