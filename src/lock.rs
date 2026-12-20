//! The `~/.dev-cache.lock` lock: `flock(2)` through `File::lock`, so shell
//! scripts using `flock(1)` on the same file interoperate.

use std::fs::{File, OpenOptions, TryLockError};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::paths::Paths;
use crate::sys::Sys;

/// Held lock; released when dropped. While it is held, the watcher may
/// take the process over (see [`crate::watch`]).
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

impl Drop for Lock {
    fn drop(&mut self) {
        crate::watch::WATCH.release();
    }
}

/// Takes the lock, waiting up to `timeout`.
///
/// # Errors
/// When the file cannot be opened or another holder keeps it past `timeout`.
pub fn acquire(paths: &Paths, sys: &dyn Sys, timeout: Duration) -> Result<Lock> {
    let path = paths.lock_file();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| Error::io("open", &path, &e))?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => {
                crate::watch::WATCH.hold(file.try_clone().ok());
                return Ok(Lock { _file: file });
            }
            Err(TryLockError::WouldBlock) if start.elapsed() < timeout => {
                sys.sleep(Duration::from_millis(100));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(Error::new(format!(
                    "{} is held by another process (another dev-cache or a cleanup script)",
                    path.display()
                )));
            }
            Err(TryLockError::Error(e)) => return Err(Error::io("lock", &path, &e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::RealSys;
    use crate::testutil::{TempDir, test_paths};

    #[test]
    fn second_holder_times_out_and_release_frees_it() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = RealSys::new(None);
        let first = acquire(&paths, &sys, Duration::ZERO).unwrap();
        let err = acquire(&paths, &sys, Duration::from_millis(150)).unwrap_err();
        assert!(err.message().contains("held by another process"));
        drop(first);
        acquire(&paths, &sys, Duration::ZERO).unwrap();
    }

    #[test]
    fn reports_unopenable_lock_file() {
        let dir = TempDir::new();
        let paths = Paths::new(dir.path().join("missing"), dir.path().into(), "d".into());
        assert!(acquire(&paths, &RealSys::new(None), Duration::ZERO).is_err());
    }
}
