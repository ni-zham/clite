//! An exclusive lock on a file, across processes (`flock` on Unix) and threads.
//!
//! The lock file is kept, never deleted: every process must lock the same inode. The OS
//! drops the lock when the process exits, so a crash never leaves a stale lock. Elsewhere
//! than Unix the standard library's lock is used (`LockFileEx` on Windows).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

static PROCESS_LOCK: Mutex<()> = Mutex::new(());

/// Held for as long as the value lives.
pub struct FileLock {
    _file: File,
    _process: MutexGuard<'static, ()>,
}

impl FileLock {
    pub fn acquire(path: &Path) -> io::Result<FileLock> {
        // Taken first and held throughout: threads of this process queue here, not on flock.
        let process = PROCESS_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        lock_exclusive(&file)?;
        Ok(FileLock { _file: file, _process: process })
    }
}

#[cfg(unix)]
fn lock_exclusive(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    loop {
        // SAFETY: flock on a descriptor we own; released when the file is closed.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(not(unix))]
fn lock_exclusive(file: &File) -> io::Result<()> {
    // Released when the file is closed, like flock.
    file.lock()
}
