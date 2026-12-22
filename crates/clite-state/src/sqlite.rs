//! Opening a SQLite file, the same way for every database of the home.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode};

/// How long a statement waits for a write of another connection.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Open the database at `path`, creating it (and its directory) when there is none. Readers and
/// a writer do not block each other (WAL), and a statement waits for another process's write
/// instead of failing. Nobody but the owner and the group can open the file.
pub fn open(path: &Path) -> Result<Connection> {
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    #[cfg(unix)]
    close_to_others(path);
    prepare(&conn).with_context(|| format!("cannot open {}", path.display()))?;
    Ok(conn)
}

fn prepare(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // The switch to WAL is the one statement that does not wait for a lock, whatever the timeout
    // says: two processes that create the database together would fail each other here.
    let started = Instant::now();
    loop {
        match conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0)) {
            Err(e) if is_busy(&e) && started.elapsed() < BUSY_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            other => return other.map(drop),
        }
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked))
}

/// Make a new file (nothing is in it yet) the owner's alone, and take away what others may do
/// with one that is there: an earlier build made it with the default permissions. SQLite gives
/// the files beside it the same access. Best effort.
///
/// By name only. Opening the file here would be a mistake: closing it again drops the locks
/// every other connection of this process holds on it.
#[cfg(unix)]
fn close_to_others(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let Ok(meta) = std::fs::metadata(&name) else { continue };
        let mode = meta.permissions().mode() & 0o777;
        let wanted = if suffix.is_empty() && meta.len() == 0 { 0o600 } else { mode & !0o007 };
        if wanted != mode {
            let _ = std::fs::set_permissions(&name, std::fs::Permissions::from_mode(wanted));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever comes second waits while the first one is still making the file.
    #[test]
    fn a_database_somebody_is_creating_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let first = Connection::open(&path).unwrap();
        first.execute_batch("BEGIN EXCLUSIVE; CREATE TABLE t (x);").unwrap();
        let second = std::thread::spawn({
            let path = path.clone();
            move || {
                open(&path).map(|conn| conn.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)))
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!second.is_finished(), "it neither fails nor goes ahead");
        first.execute_batch("COMMIT").unwrap();
        assert_eq!(second.join().unwrap().unwrap().unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn nobody_else_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode =
            |name: &str| std::fs::metadata(dir.path().join(name)).unwrap().permissions().mode() & 0o777;
        let conn = open(&dir.path().join("new.db")).unwrap();
        conn.execute_batch("CREATE TABLE t (x)").unwrap();
        assert_eq!((mode("new.db"), mode("new.db-wal"), mode("new.db-shm")), (0o600, 0o600, 0o600));

        let old = dir.path().join("old.db");
        Connection::open(&old).unwrap().execute_batch("CREATE TABLE t (x)").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o664)).unwrap();
        drop(open(&old).unwrap());
        assert_eq!(mode("old.db"), 0o660, "the group keeps what it was given");
    }
}
