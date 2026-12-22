//! Exclusive locks on a file, across processes (`flock` on Unix) and threads.
//!
//! The lock file is kept, never deleted: every process must lock the same inode. The OS
//! drops the lock when the process exits, so a crash never leaves a stale lock. Elsewhere
//! than Unix the standard library's lock is used (`LockFileEx` on Windows).
//!
//! A lock belongs to the opened file, not to the process: two threads that open the same path
//! exclude each other too, and different paths never wait for one another.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

fn open(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)
}

/// Held for as long as the value lives. Whoever holds one must not ask for the same path again
/// before letting it go: that waits for itself.
pub struct FileLock {
    file: File,
}

impl FileLock {
    /// Wait for the lock at `path`.
    pub fn acquire(path: &Path) -> io::Result<FileLock> {
        let file = open(path)?;
        sys::lock(&file)?;
        Ok(FileLock { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        sys::unlock(&self.file);
    }
}

/// A lock one process holds for as long as it runs (the gateway, the listener for other agents),
/// or for a piece of work with waiting in it (a token refresh), where [`FileLock`] guards a single
/// change. The OS drops it with the process, so a crash leaves nothing stale. The file names the
/// holder's process id.
pub struct InstanceLock {
    file: File,
}

/// Tries before a lock counts as taken: [`InstanceLock::is_held`] looks by sharing the lock for
/// an instant, and that must not pass for a holder.
const TRIES: u32 = 5;
const BETWEEN_TRIES: Duration = Duration::from_millis(5);
/// How often [`InstanceLock::acquire_within`] looks again.
const BETWEEN_LOOKS: Duration = Duration::from_millis(25);

impl InstanceLock {
    /// `None` when somebody else holds it.
    pub fn try_acquire(path: &Path) -> io::Result<Option<InstanceLock>> {
        for left in (0..TRIES).rev() {
            if let Some(lock) = InstanceLock::attempt(path)? {
                return Ok(Some(lock));
            }
            if left > 0 {
                std::thread::sleep(BETWEEN_TRIES);
            }
        }
        Ok(None)
    }

    /// Wait for whoever holds it, at most `limit`, without holding up the thread.
    pub async fn acquire_within(path: &Path, limit: Duration) -> io::Result<Option<InstanceLock>> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(lock) = InstanceLock::attempt(path)? {
                return Ok(Some(lock));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(BETWEEN_LOOKS).await;
        }
    }

    fn attempt(path: &Path) -> io::Result<Option<InstanceLock>> {
        let mut file = open(path)?;
        if !sys::try_lock(&file)? {
            return Ok(None);
        }
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        Ok(Some(InstanceLock { file }))
    }

    /// Whether a running process holds the lock at `path`. Any number may ask at once: nobody
    /// who asks is taken for the holder.
    pub fn is_held(path: &Path) -> bool {
        match File::open(path) {
            Ok(file) => matches!(sys::try_share(&file), Ok(false)),
            Err(_) => false,
        }
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        sys::unlock(&self.file);
    }
}

/// Locks inside this process, by name: whoever asks for the same name gets the same lock, and
/// different names never wait for one another. A lock is gone once nobody holds or awaits it.
pub struct NamedLocks<L>(Mutex<BTreeMap<String, Weak<L>>>);

impl<L: Default> NamedLocks<L> {
    pub const fn new() -> Self {
        NamedLocks(Mutex::new(BTreeMap::new()))
    }

    pub fn of(&self, name: &str) -> Arc<L> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(lock) = locks.get(name).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(L::default());
        locks.insert(name.to_string(), Arc::downgrade(&lock));
        lock
    }
}

impl<L: Default> Default for NamedLocks<L> {
    fn default() -> Self {
        NamedLocks::new()
    }
}

#[cfg(unix)]
mod sys {
    use std::fs::File;
    use std::io;
    use std::os::unix::io::AsRawFd;

    fn flock(file: &File, operation: libc::c_int) -> io::Result<()> {
        loop {
            // SAFETY: flock on a descriptor that stays open for the call.
            if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn attempt(file: &File, operation: libc::c_int) -> io::Result<bool> {
        match flock(file, operation | libc::LOCK_NB) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn lock(file: &File) -> io::Result<()> {
        flock(file, libc::LOCK_EX)
    }

    pub fn try_lock(file: &File) -> io::Result<bool> {
        attempt(file, libc::LOCK_EX)
    }

    pub fn try_share(file: &File) -> io::Result<bool> {
        attempt(file, libc::LOCK_SH)
    }

    /// Closing the file is not enough: a command another thread is just starting has a copy of
    /// the descriptor until it runs, and would keep the lock that long.
    pub fn unlock(file: &File) {
        let _ = flock(file, libc::LOCK_UN);
    }
}

#[cfg(not(unix))]
mod sys {
    use std::fs::{File, TryLockError};
    use std::io;

    fn attempt(result: Result<(), TryLockError>) -> io::Result<bool> {
        match result {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn lock(file: &File) -> io::Result<()> {
        file.lock()
    }

    pub fn try_lock(file: &File) -> io::Result<bool> {
        attempt(file.try_lock())
    }

    pub fn try_share(file: &File) -> io::Result<bool> {
        attempt(file.try_lock_shared())
    }

    pub fn unlock(file: &File) {
        let _ = file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_has_one_lock_for_as_long_as_it_is_used() {
        let locks = NamedLocks::<Mutex<()>>::new();
        let one = locks.of("a");
        assert!(Arc::ptr_eq(&one, &locks.of("a")));
        assert!(!Arc::ptr_eq(&one, &locks.of("b")));
        let held = one.lock().unwrap();
        assert!(locks.of("a").try_lock().is_err() && locks.of("b").try_lock().is_ok());
        drop(held);
        drop(one);
        locks.of("c");
        assert_eq!(locks.0.lock().unwrap().len(), 1, "locks nobody uses are kept");
    }

    #[test]
    fn one_instance_at_a_time_and_nothing_left_when_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("made/for/it/.lock");
        assert!(!InstanceLock::is_held(&path));
        let first = InstanceLock::try_acquire(&path).unwrap().expect("nobody holds it");
        assert!(InstanceLock::is_held(&path));
        assert!(InstanceLock::try_acquire(&path).unwrap().is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), std::process::id().to_string());
        drop(first);
        assert!(!InstanceLock::is_held(&path));
        assert!(InstanceLock::try_acquire(&path).unwrap().is_some());
    }

    #[test]
    fn looking_is_never_taken_for_holding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".lock");
        std::fs::write(&path, "").unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let running = || !stop.load(std::sync::atomic::Ordering::Relaxed);
        std::thread::scope(|scope| {
            let looking: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| (0..3000).filter(|_| InstanceLock::is_held(&path)).count()))
                .collect();
            for seen in looking {
                assert_eq!(seen.join().unwrap(), 0, "nobody holds it");
            }
            // And one who wants it gets it, whoever is looking.
            for _ in 0..4 {
                scope.spawn(|| {
                    while running() {
                        InstanceLock::is_held(&path);
                        std::thread::sleep(Duration::from_micros(500));
                    }
                });
            }
            let refused = (0..300).filter(|_| InstanceLock::try_acquire(&path).unwrap().is_none()).count();
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(refused, 0, "a look passed for a holder");
        });
    }

    #[test]
    fn threads_wait_for_the_same_path_only() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.lock"), dir.path().join("b.lock"));
        let held = FileLock::acquire(&a).unwrap();
        // Another path is free.
        drop(FileLock::acquire(&b).unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = std::thread::spawn({
            let a = a.clone();
            move || {
                let _lock = FileLock::acquire(&a).unwrap();
                tx.send(()).unwrap();
            }
        });
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "the same path waits");
        drop(held);
        rx.recv_timeout(Duration::from_secs(10)).expect("and goes on when it is let go");
        waiting.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_of_the_descriptor_does_not_keep_the_lock() {
        use std::os::fd::AsFd;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".lock");
        let lock = FileLock::acquire(&path).unwrap();
        // What a command being started by another thread holds between fork and exec.
        let copy = lock.file.as_fd().try_clone_to_owned().unwrap();
        drop(lock);
        assert!(!InstanceLock::is_held(&path));
        drop(copy);
    }
}
