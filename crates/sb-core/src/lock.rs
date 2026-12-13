//! The Vault-scoped writer lock: an exclusive `flock` on
//! `<git-common-dir>/second-brain-writer.lock`.
//!
//! Writers (`write`, `approve`, `index`, `recover`, ...) wait for it up to [`WRITER_WAIT`] and
//! are refused `busy` after that; readers that only want to refresh a stale index try it once
//! without waiting ([`WriterLock::try_acquire`]) and serve the current index when it is held. A
//! `flock` belongs to one open file description, so two acquisitions in one process exclude each
//! other just as two processes do, and the lock is released when the guard drops or the process
//! dies.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The lock file's name under the Git common directory.
pub const LOCK_FILE: &str = "second-brain-writer.lock";

/// How long a writer waits before it is refused `busy`.
pub const WRITER_WAIT: Duration = Duration::from_secs(30);

/// Why the lock was not taken.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("another writer held {} for {waited:?}", path.display())]
    Busy { path: PathBuf, waited: Duration },
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
}

/// A held writer lock; dropping it releases the lock.
#[derive(Debug)]
pub struct WriterLock {
    file: File,
    path: PathBuf,
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        // Closing this descriptor alone can leave the lock held by a child between fork and exec.
        // SAFETY: the guard still owns the open descriptor that acquired the flock.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn open(path: &Path) -> Result<(File, PathBuf), LockError> {
    let path = path.to_owned();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .map_err(|source| LockError::Io {
            path: path.clone(),
            source,
        })?;
    Ok((file, path))
}

fn try_flock(file: &File) -> io::Result<bool> {
    loop {
        // SAFETY: the descriptor is open for the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            // A signal arrived during the call: ask again.
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(error),
        }
    }
}

impl WriterLock {
    /// Takes the lock, waiting up to `wait`.
    pub fn acquire(common_dir: &Path, wait: Duration) -> Result<WriterLock, LockError> {
        let (file, path) = open(&common_dir.join(LOCK_FILE))?;
        Self::wait_for(file, path, wait)
    }

    /// Takes an exclusive lock on the directory `dir` itself, waiting up to `wait`: the same
    /// lock for another resource, such as a backup destination, without adding a file to it.
    pub fn acquire_dir(dir: &Path, wait: Duration) -> Result<WriterLock, LockError> {
        let file = File::open(dir).map_err(|source| LockError::Io {
            path: dir.to_owned(),
            source,
        })?;
        Self::wait_for(file, dir.to_owned(), wait)
    }

    fn wait_for(file: File, path: PathBuf, wait: Duration) -> Result<WriterLock, LockError> {
        let began = Instant::now();
        let mut pause = Duration::from_millis(2);
        loop {
            match try_flock(&file) {
                Ok(true) => return Ok(WriterLock { file, path }),
                Ok(false) => {}
                Err(source) => return Err(LockError::Io { path, source }),
            }
            let waited = began.elapsed();
            if waited >= wait {
                return Err(LockError::Busy { path, waited });
            }
            std::thread::sleep(pause.min(wait - waited));
            pause = (pause * 2).min(Duration::from_millis(50));
        }
    }

    /// Takes the lock only if nobody holds it (`LOCK_NB`).
    pub fn try_acquire(common_dir: &Path) -> Result<Option<WriterLock>, LockError> {
        let (file, path) = open(&common_dir.join(LOCK_FILE))?;
        match try_flock(&file) {
            Ok(true) => Ok(Some(WriterLock { file, path })),
            Ok(false) => Ok(None),
            Err(source) => Err(LockError::Io { path, source }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_within_one_process() {
        let dir = tempfile::tempdir().unwrap();
        let held = WriterLock::acquire(dir.path(), WRITER_WAIT).unwrap();
        assert!(WriterLock::try_acquire(dir.path()).unwrap().is_none());
        let err = WriterLock::acquire(dir.path(), Duration::from_millis(30)).unwrap_err();
        assert!(matches!(err, LockError::Busy { .. }));
        // A concurrent fork retains this open file description until the child execs.
        let inherited = held.file.try_clone().unwrap();
        drop(held);
        assert!(WriterLock::try_acquire(dir.path()).unwrap().is_some());
        drop(inherited);
        // A directory lock adds nothing to the directory and excludes a second holder.
        let other = tempfile::tempdir().unwrap();
        let held = WriterLock::acquire_dir(other.path(), WRITER_WAIT).unwrap();
        let err = WriterLock::acquire_dir(other.path(), Duration::from_millis(30)).unwrap_err();
        assert!(matches!(err, LockError::Busy { .. }));
        assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
        drop(held);
        WriterLock::acquire_dir(other.path(), Duration::ZERO).unwrap();
    }

    #[test]
    fn a_waiting_writer_gets_the_lock_when_released() {
        let dir = tempfile::tempdir().unwrap();
        let held = WriterLock::acquire(dir.path(), WRITER_WAIT).unwrap();
        let path = dir.path().to_owned();
        let waiter = std::thread::spawn(move || {
            WriterLock::acquire(&path, Duration::from_secs(5)).map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        waiter.join().unwrap().unwrap();
    }
}
