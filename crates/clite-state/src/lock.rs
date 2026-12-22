//! Exclusive locks on a file, across processes (`flock` on Unix) and threads.
//!
//! The lock file is kept, never deleted: every process must lock the same inode. The OS
//! drops the lock when the process exits, so a crash never leaves a stale lock. Elsewhere
//! than Unix the standard library's lock is used (`LockFileEx` on Windows).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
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

/// A lock one process holds for as long as it runs (the gateway, the listener for other agents),
/// where [`FileLock`] guards a single change. It is never waited for, and the OS drops it with
/// the process, so a crash leaves nothing stale. The file names the holder's process id.
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// `None` when somebody else holds it.
    pub fn try_acquire(path: &Path) -> io::Result<Option<InstanceLock>> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        if !try_lock(&file) {
            return Ok(None);
        }
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        Ok(Some(InstanceLock { _file: file }))
    }

    /// Whether a running process holds the lock at `path`.
    pub fn is_held(path: &Path) -> bool {
        match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => !try_lock(&file),
            Err(_) => false,
        }
    }
}

#[cfg(unix)]
fn try_lock(file: &File) -> bool {
    use std::os::unix::io::AsRawFd;
    // SAFETY: flock on a descriptor we own; released when the file is closed.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

#[cfg(not(unix))]
fn try_lock(file: &File) -> bool {
    // The standard library's lock (`LockFileEx` on Windows); released when the file is closed.
    file.try_lock().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_instance_at_a_time_and_nothing_left_when_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("made/for/it/.lock");
        assert!(!InstanceLock::is_held(&path));
        let first = InstanceLock::try_acquire(&path).unwrap().expect("nobody holds it");
        assert!(InstanceLock::is_held(&path));
        assert!(InstanceLock::try_acquire(&path).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), std::process::id().to_string());
        // It does not stand in the way of the short locks, which queue in this process.
        drop(FileLock::acquire(&dir.path().join(".other.lock")).unwrap());
        drop(first);
        assert!(!InstanceLock::is_held(&path));
        assert!(InstanceLock::try_acquire(&path).unwrap().is_some());
    }
}
