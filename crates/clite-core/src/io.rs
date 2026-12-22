//! Filesystem helpers.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::lock::FileLock;

/// Write `data` to `path` atomically: a temp file in the same directory, fsync, rename. A file
/// that is already there keeps its permissions (and its owner, where that is allowed), and a
/// link stays one: the file it points to is written.
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    replace(path, data, false)
}

/// [`atomic_write`] for what is nobody else's business (keys, tokens, conversations): only the
/// owner can read the result, whatever the file allowed before.
pub fn atomic_write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    replace(path, data, true)
}

/// Make `dir` (and what is missing above it), or take over the one that is there: only the
/// owner gets into it.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// The last `max` bytes of the file at `path`, and whether that is all of it.
pub fn read_tail(path: &Path, max: u64) -> io::Result<(Vec<u8>, bool)> {
    let mut file = File::open(path)?;
    let skipped = file.metadata()?.len().saturating_sub(max);
    file.seek(SeekFrom::Start(skipped))?;
    let mut tail = Vec::new();
    file.take(max).read_to_end(&mut tail)?;
    Ok((tail, skipped == 0))
}

fn replace(path: &Path, data: &[u8], private: bool) -> io::Result<()> {
    let linked = path.is_symlink().then(|| std::fs::canonicalize(path).ok()).flatten();
    let path = linked.as_deref().unwrap_or(path);
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    // Part of the name only: with the whole of a long one the temp file's would be too long.
    let name: String = path.file_name().and_then(|n| n.to_str()).unwrap_or("file").chars().take(40).collect();
    let tmp = dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = (|| {
        let old = std::fs::metadata(path).ok();
        let mut file = create(&tmp, private || old.is_some())?;
        // Before the data goes in: the temp file is never open to more people than the target.
        if let Some(old) = &old {
            keep_access(&file, old, private);
        }
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// A new file; with `private`, only the owner can open it.
fn create(path: &Path, private: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    options.open(path)
}

/// Give `file` the owner and (unless `private`) the permissions `old` has. Best effort: only
/// root may hand a file to somebody else.
fn keep_access(file: &File, old: &std::fs::Metadata, private: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(new) = file.metadata()
            && (new.uid(), new.gid()) != (old.uid(), old.gid())
        {
            let _ = std::os::unix::fs::fchown(file, Some(old.uid()), Some(old.gid()));
        }
    }
    if !private {
        let _ = file.set_permissions(old.permissions());
    }
}

/// Put the directory `new` in the place `place`; what was there is at `new` afterwards. On
/// Linux it is one step: nobody finds the place empty, and no crash leaves it so. When it fails,
/// the old one is still there.
pub fn swap_dir(new: &Path, place: &Path) -> io::Result<()> {
    if !place.exists() {
        return std::fs::rename(new, place);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other);
        let (a, b) = (c(new)?, c(place)?);
        // SAFETY: both are NUL-terminated paths that outlive the call.
        let done = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        };
        if done == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // A file system or a kernel that cannot do it: two steps, as elsewhere.
        if !matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EPERM)) {
            return Err(error);
        }
    }
    let aside = new.with_file_name(format!(
        "{}.previous",
        new.file_name().and_then(|n| n.to_str()).unwrap_or("directory")
    ));
    let _ = std::fs::remove_dir_all(&aside); // left by a crash; `place` is whole again
    std::fs::rename(place, &aside)?;
    if let Err(e) = std::fs::rename(new, place) {
        std::fs::rename(&aside, place)?;
        return Err(e);
    }
    let _ = std::fs::rename(&aside, new);
    Ok(())
}

// ── small JSON files several processes change ─────────────────────────────────────────────

/// The JSON file at `path`; `None` when there is none, or an empty one. One that cannot be read,
/// or that holds something else (`InvalidData`), is an error: neither is the same as no file.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let named = |kind, e: &dyn std::fmt::Display| io::Error::new(kind, format!("{}: {e}", path.display()));
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(named(e.kind(), &e)),
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|e| named(io::ErrorKind::InvalidData, &e))
}

/// Change the JSON file at `path`, readable by the owner only. It is locked (`lock` is the lock
/// file) from the read to the write, so that of two changes at the same time neither is lost.
/// `change` says whether there is something to write. A file that is not what it should be is
/// kept beside the new one, as `<name>.corrupt-<time>`; one that cannot be read is an error.
pub fn update_json<T, R>(path: &Path, lock: &Path, change: impl FnOnce(&mut T) -> (R, bool)) -> io::Result<R>
where
    T: DeserializeOwned + Serialize + Default,
{
    let _lock = FileLock::acquire(lock)?;
    let (mut value, corrupt) = match read_json::<T>(path) {
        Ok(value) => (value.unwrap_or_default(), false),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => (T::default(), true),
        Err(e) => return Err(e),
    };
    let (result, changed) = change(&mut value);
    if changed {
        if corrupt {
            let kept = keep_corrupt(path)?;
            tracing::warn!("{} could not be read; it is kept as {}", path.display(), kept.display());
        }
        let text = serde_json::to_string_pretty(&value).map_err(io::Error::other)? + "\n";
        atomic_write_private(path, text.as_bytes())?;
    }
    Ok(result)
}

/// Copy a damaged file aside before something else is written in its place.
pub fn keep_corrupt(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let seconds =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let copy = (0..)
        .map(|n| match n {
            0 => path.with_file_name(format!("{name}.corrupt-{seconds}")),
            n => path.with_file_name(format!("{name}.corrupt-{seconds}-{n}")),
        })
        .find(|copy| !copy.exists())
        .expect("a free name");
    atomic_write_private(&copy, &std::fs::read(path)?)?;
    Ok(copy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_a_link() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let real = elsewhere.path().join("config.yaml");
        std::fs::write(&real, "old").unwrap();
        let link = dir.path().join("config.yaml");
        symlink(&real, &link).unwrap();
        atomic_write(&link, b"new").unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(&real).unwrap(), b"new");
        assert_eq!(
            (names(dir.path()), names(elsewhere.path())),
            (vec!["config.yaml".into()], vec!["config.yaml".into()])
        );
        // One that leads nowhere gives way to the file.
        let lost = dir.path().join("lost");
        symlink(dir.path().join("nowhere"), &lost).unwrap();
        atomic_write(&lost, b"x").unwrap();
        assert!(!lost.is_symlink());
        assert_eq!(names(dir.path()), ["config.yaml", "lost"]);
    }

    #[test]
    fn directories_change_places() {
        let dir = tempfile::tempdir().unwrap();
        let (new, place) = (dir.path().join("new"), dir.path().join("place"));
        let make = |path: &Path, text: &str| {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("file"), text).unwrap();
        };
        make(&new, "one");
        swap_dir(&new, &place).unwrap();
        assert_eq!(names(dir.path()), ["place"]);
        make(&new, "two");
        swap_dir(&new, &place).unwrap();
        let read = |path: &Path| std::fs::read_to_string(path.join("file")).unwrap();
        assert_eq!((read(&place).as_str(), read(&new).as_str()), ("two", "one"));
        assert!(swap_dir(&dir.path().join("missing"), &place).is_err());
        assert_eq!((names(dir.path()), read(&place)), (vec!["new".into(), "place".into()], "two".into()));
    }

    /// Times are stored as numbers and compared later: they must come back as they were.
    #[test]
    fn stored_times_come_back_exactly() {
        for n in 0..2000 {
            let time = 1_766_371_234.0 + f64::from(n) * 0.012_345_678_9;
            let text = serde_json::to_string(&time).unwrap();
            assert_eq!(serde_json::from_str::<f64>(&text).unwrap(), time, "{text}");
        }
    }

    #[test]
    fn a_write_that_fails_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        // A directory in the target's place: the rename fails after the temp file is written.
        let target = dir.path().join("taken");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("inside"), "x").unwrap();
        assert!(atomic_write(&target, b"data").is_err());
        assert!(atomic_write_private(&target, b"data").is_err());
        assert_eq!(names(dir.path()), ["taken"]);
    }

    #[test]
    fn the_longest_name_a_file_can_have_can_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let name = "n".repeat(255);
        atomic_write(&dir.path().join(&name), b"data").unwrap();
        assert_eq!(names(dir.path()), [name]);
    }

    #[cfg(unix)]
    #[test]
    fn permissions_are_kept_and_private_means_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "old").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
        atomic_write(&script, b"new").unwrap();
        assert_eq!((mode(&script), std::fs::read_to_string(&script).unwrap().as_str()), (0o750, "new"));

        let keys = dir.path().join("made/for/it/keys.json");
        atomic_write_private(&keys, b"1").unwrap();
        assert_eq!(mode(&keys), 0o600);
        // One that was open to others is closed.
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o644)).unwrap();
        atomic_write_private(&keys, b"2").unwrap();
        assert_eq!((mode(&keys), std::fs::read_to_string(&keys).unwrap().as_str()), (0o600, "2"));
        assert_eq!(names(keys.parent().unwrap()), ["keys.json"]);
    }

    #[test]
    fn a_damaged_file_is_kept_and_an_unreadable_one_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (path, lock) = (dir.path().join("list.json"), dir.path().join(".list.lock"));
        let add = |n: u32| {
            update_json(&path, &lock, |list: &mut Vec<u32>| {
                list.push(n);
                (list.len(), true)
            })
        };
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), None);
        assert_eq!((add(1).unwrap(), add(2).unwrap()), (1, 2));
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), Some(vec![1, 2]));

        std::fs::write(&path, "[1, 2").unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        // Looking changes nothing, not even beside it.
        update_json(&path, &lock, |_: &mut Vec<u32>| ((), false)).unwrap();
        assert_eq!(names(dir.path()), [".list.lock", "list.json"]);
        assert_eq!(add(3).unwrap(), 1);
        let kept = names(dir.path()).into_iter().find(|n| n.starts_with("list.json.corrupt-")).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join(kept)).unwrap(), "[1, 2");

        // A directory in its place stands for whatever cannot be read.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(add(4).is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn changes_made_at_the_same_time_all_stay() {
        let dir = tempfile::tempdir().unwrap();
        let (path, lock) = (dir.path().join("list.json"), dir.path().join(".list.lock"));
        std::thread::scope(|scope| {
            for n in 0..8u32 {
                let (path, lock) = (&path, &lock);
                scope.spawn(move || {
                    for i in 0..10 {
                        update_json(path, lock, |list: &mut Vec<u32>| (list.push(n * 10 + i), true)).unwrap();
                    }
                });
            }
        });
        let mut list = read_json::<Vec<u32>>(&path).unwrap().unwrap();
        list.sort();
        assert_eq!(list, (0..80).collect::<Vec<_>>());
    }
}
