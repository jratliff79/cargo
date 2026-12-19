//! Reclaimable file locks for shared object storage.
//!
//! A waiter may open a lock file just before garbage collection unlinks it, so
//! acquisition revalidates that the locked descriptor still matches the path on
//! disk. Collectors perform the same check before unlinking.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::util::flock;

/// Opens and locks `path`, retrying if a concurrent collector unlinked the file
/// between `open` and lock acquisition.
pub(crate) fn lock(
    path: &Path,
    mut acquire: impl FnMut(&File) -> io::Result<()>,
) -> io::Result<File> {
    match try_lock(path, |file| acquire(file).map(|()| true))? {
        Some(file) => Ok(file),
        None => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "lock acquisition returned false",
        )),
    }
}

/// Opens `path` and attempts a lock operation that returns `Ok(true)` if
/// acquired or `Ok(false)` if contended.
///
/// Revalidates [`is_current`] after acquiring so an unlinked lock file is
/// transparently retried.
pub(crate) fn try_lock(
    path: &Path,
    mut acquire: impl FnMut(&File) -> io::Result<bool>,
) -> io::Result<Option<File>> {
    loop {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid storage lock",
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path)?;
        if !acquire(&file)? {
            return Ok(None);
        }
        if is_current(&file, path)? {
            return Ok(Some(file));
        }
        let _ = flock::unlock(&file);
    }
}

/// Attempts to acquire an exclusive lock at `path` without blocking.
///
/// Returns `Ok(None)` when another process currently holds the lock.
pub(crate) fn try_lock_exclusive(path: &Path) -> io::Result<Option<File>> {
    try_lock(path, |file| match flock::try_lock_exclusive(file) {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    })
}

/// Returns whether `file` is still the inode currently linked at `path`.
///
/// Must be called while holding a shared or exclusive lock on `file`.
pub(crate) fn is_current(file: &File, path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::MetadataExt as _;
        let held = file.metadata()?;
        std::fs::metadata(path)
            .map(|current| (held.dev(), held.ino()) == (current.dev(), current.ino()))
    };
    #[cfg(not(unix))]
    let result = {
        let held = same_file::Handle::from_file(file.try_clone()?)?;
        same_file::Handle::from_path(path).map(|current| held == current)
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        result => result,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn lock_rejects_dangling_links() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let foreign = temp.path().join("foreign");
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        assert!(try_lock_exclusive(&path).is_err());
        assert!(!foreign.exists());
    }

    #[test]
    fn retries_a_lock_unlinked_between_open_and_acquire() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pin");
        let mut acquisitions = 0;
        let held = lock(&path, |file| {
            acquisitions += 1;
            if acquisitions == 1 {
                let collector = File::options().read(true).write(true).open(&path)?;
                flock::lock_exclusive(&collector)?;
                std::fs::remove_file(&path)?;
                let _ = flock::unlock(&collector);
            }
            flock::lock_exclusive(file)
        })
        .unwrap();
        assert_eq!(acquisitions, 2);
        assert!(is_current(&held, &path).unwrap());
        assert!(try_lock_exclusive(&path).unwrap().is_none());
        let _ = flock::unlock(&held);
        let exclusive = try_lock_exclusive(&path).unwrap().unwrap();
        let _ = flock::unlock(&exclusive);
    }
}
