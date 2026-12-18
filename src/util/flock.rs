//! File-locking support.
//!
//! This module defines the [`Filesystem`] type which is an abstraction over a
//! filesystem, ensuring that access to the filesystem is only done through
//! coordinated locks.
//!
//! The [`FileLock`] type represents a locked file, and provides access to the
//! file.

use std::fs::TryLockError;
use std::fs::{File, OpenOptions};
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Display, Path, PathBuf};

use anyhow::Context as _;
use cargo_util::paths;

use crate::util::GlobalContext;
use crate::util::errors::CargoResult;
use crate::util::style;

pub(crate) use self::imp::lock_exclusive;
pub(crate) use self::imp::lock_shared;
pub(crate) use self::imp::try_lock_exclusive;
pub(crate) use self::imp::try_lock_shared;
pub(crate) use self::imp::unlock;

/// Mount classification of a lock directory or an opened lock file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LockMount {
    Nfs,
    Other,
}

impl LockMount {
    pub(crate) fn for_path(path: &Path) -> Self {
        if is_on_nfs_mount(path) {
            Self::Nfs
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LockSkipReason {
    NfsFile,
    UnsupportedOperation,
}

/// Result of a single non-blocking probe.
#[must_use]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LockAttempt {
    Acquired,
    WouldBlock,
    Skipped { reason: LockSkipReason },
}

impl LockAttempt {
    fn into_best_effort(self, path: PathBuf, file: File) -> Option<FileLock> {
        match self {
            Self::Acquired | Self::Skipped { .. } => Some(FileLock {
                f: Some(file),
                path,
            }),
            Self::WouldBlock => None,
        }
    }
}

/// Keep any opened file alive with the layout. There is nothing to unlock.
#[must_use]
pub(crate) enum SkippedLock {
    NfsRoot,
    NfsFile { _file: File },
    UnsupportedOperation { _file: File },
}

impl SkippedLock {
    pub(crate) fn description(&self) -> &'static str {
        match self {
            Self::NfsRoot => "the directory is on NFS",
            Self::NfsFile { .. } => "the lock file is on NFS",
            Self::UnsupportedOperation { .. } => "the filesystem does not support locking",
        }
    }
}

/// A completed directory lock request. Only an acquired guard protects data.
#[must_use]
pub(crate) enum LockOpen {
    Acquired { guard: FileLock },
    Skipped { skipped: SkippedLock },
}

/// Keep the path until the caller selects the best-effort or typed interface.
struct OpenedLock {
    file: File,
    path: PathBuf,
    skip: Option<LockSkipReason>,
}

impl OpenedLock {
    fn into_best_effort(self) -> FileLock {
        FileLock {
            f: Some(self.file),
            path: self.path,
        }
    }

    fn into_outcome(self) -> LockOpen {
        let skipped = match self.skip {
            None => {
                return LockOpen::Acquired {
                    guard: self.into_best_effort(),
                };
            }
            Some(LockSkipReason::NfsFile) => SkippedLock::NfsFile { _file: self.file },
            Some(LockSkipReason::UnsupportedOperation) => {
                SkippedLock::UnsupportedOperation { _file: self.file }
            }
        };
        LockOpen::Skipped { skipped }
    }
}

/// A locked file.
///
/// This provides access to file while holding a lock on the file. This type
/// implements the [`Read`], [`Write`], and [`Seek`] traits to provide access
/// to the underlying file.
///
/// Locks are either shared (multiple processes can access the file) or
/// exclusive (only one process can access the file).
///
/// This type is created via methods on the [`Filesystem`] type.
///
/// When this value is dropped, the lock will be released.
#[derive(Debug)]
pub struct FileLock {
    f: Option<File>,
    path: PathBuf,
}

impl FileLock {
    /// Returns the underlying file handle of this lock.
    pub fn file(&self) -> &File {
        self.f.as_ref().unwrap()
    }

    /// Returns the underlying path that this lock points to.
    ///
    /// Note that special care must be taken to ensure that the path is not
    /// referenced outside the lifetime of this lock.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the parent path containing this file
    pub fn parent(&self) -> &Path {
        self.path.parent().unwrap()
    }

    /// Removes all sibling files to this locked file.
    ///
    /// This can be useful if a directory is locked with a sentinel file but it
    /// needs to be cleared out as it may be corrupt.
    pub fn remove_siblings(&self) -> CargoResult<()> {
        let path = self.path();
        for entry in path.parent().unwrap().read_dir()? {
            let entry = entry?;
            if Some(&entry.file_name()[..]) == path.file_name() {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                paths::remove_dir_all(entry.path())?;
            } else {
                paths::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// Renames the file and updates the internal path.
    ///
    /// This method performs a filesystem rename operation using [`std::fs::rename`]
    /// while keeping the FileLock's internal path synchronized with the actual
    /// file location.
    ///
    /// ## Difference from `std::fs::rename`
    ///
    /// - `std::fs::rename(old, new)` only moves the file on the filesystem
    /// - `FileLock::rename(new)` moves the file AND updates `self.path` to point to the new location
    pub fn rename<P: AsRef<Path>>(&mut self, new_path: P) -> CargoResult<()> {
        let new_path = new_path.as_ref();
        std::fs::rename(&self.path, new_path).with_context(|| {
            format!(
                "failed to rename {} to {}",
                self.path.display(),
                new_path.display()
            )
        })?;
        self.path = new_path.to_path_buf();
        Ok(())
    }
}

impl Read for FileLock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file().read(buf)
    }
}

impl Seek for FileLock {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file().seek(to)
    }
}

impl Write for FileLock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file().flush()
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(f) = self.f.take() {
            if let Err(e) = unlock(&f) {
                tracing::warn!("failed to release lock: {e:?}");
            }
        }
    }
}

/// A "filesystem" is intended to be a globally shared, hence locked, resource
/// in Cargo.
///
/// The `Path` of a filesystem cannot be learned unless it's done in a locked
/// fashion, and otherwise functions on this structure are prepared to handle
/// concurrent invocations across multiple instances of Cargo.
///
/// The methods on `Filesystem` that open files return a [`FileLock`] which
/// holds the lock, and that type provides methods for accessing the
/// underlying file.
///
/// If the blocking methods (like [`Filesystem::open_ro_shared`]) detect that
/// they will block, then they will display a message to the user letting them
/// know it is blocked. There are non-blocking variants starting with the
/// `try_` prefix like [`Filesystem::try_open_ro_shared_create`].
///
/// The behavior of locks acquired by the `Filesystem` depend on the operating
/// system. On unix-like system, they are advisory using [`flock`] (or
/// process-scoped `fcntl` locks on Solaris), and thus not enforced against
/// processes which do not try to acquire the lock. On Windows, they are
/// mandatory using [`LockFileEx`], enforced against all processes.
///
/// This **does not** guarantee that a lock is acquired. In some cases, for
/// example on filesystems that don't support locking, it will return a
/// [`FileLock`] even though the filesystem lock was not acquired. This is
/// intended to provide a graceful fallback instead of refusing to work.
/// Usually there aren't multiple processes accessing the same resource. In
/// that case, it is the user's responsibility to not run concurrent
/// processes.
///
/// [`flock`]: https://linux.die.net/man/2/flock
/// [`LockFileEx`]: https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filesystem {
    root: PathBuf,
}

impl Filesystem {
    /// Creates a new filesystem to be rooted at the given path.
    pub fn new(path: PathBuf) -> Filesystem {
        Filesystem { root: path }
    }

    /// Like `Path::join`, creates a new filesystem rooted at this filesystem
    /// joined with the given path.
    pub fn join<T: AsRef<Path>>(&self, other: T) -> Filesystem {
        Filesystem::new(self.root.join(other))
    }

    /// Like `Path::push`, pushes a new path component onto this filesystem.
    pub fn push<T: AsRef<Path>>(&mut self, other: T) {
        self.root.push(other);
    }

    /// Consumes this filesystem and returns the underlying `PathBuf`.
    ///
    /// Note that this is a relatively dangerous operation and should be used
    /// with great caution!.
    pub fn into_path_unlocked(self) -> PathBuf {
        self.root
    }

    /// Returns the underlying `Path`.
    ///
    /// Note that this is a relatively dangerous operation and should be used
    /// with great caution!.
    pub fn as_path_unlocked(&self) -> &Path {
        &self.root
    }

    /// Creates the directory pointed to by this filesystem.
    ///
    /// Handles errors where other Cargo processes are also attempting to
    /// concurrently create this directory.
    pub fn create_dir(&self) -> CargoResult<()> {
        paths::create_dir_all(&self.root)
    }

    /// Returns an adaptor that can be used to print the path of this
    /// filesystem.
    pub fn display(&self) -> Display<'_> {
        self.root.display()
    }

    /// Opens read-write exclusive access to a file, returning the locked
    /// version of a file.
    ///
    /// This function will create a file at `path` if it doesn't already exist
    /// (including intermediate directories), and then it will acquire an
    /// exclusive lock on `path`. If the process must block waiting for the
    /// lock, the `msg` is printed to [`GlobalContext`].
    ///
    /// The returned file can be accessed to look at the path and also has
    /// read/write access to the underlying file.
    pub fn open_rw_exclusive_create<P>(
        &self,
        path: P,
        gctx: &GlobalContext,
        msg: &str,
    ) -> CargoResult<FileLock>
    where
        P: AsRef<Path>,
    {
        Ok(self
            .open_exclusive_create(path.as_ref(), gctx, msg)?
            .into_best_effort())
    }

    /// Like [`Self::open_rw_exclusive_create`], preserving the reason for a skipped lock.
    pub(crate) fn open_rw_exclusive_create_with_outcome<P: AsRef<Path>>(
        &self,
        path: P,
        gctx: &GlobalContext,
        msg: &str,
    ) -> CargoResult<LockOpen> {
        Ok(self
            .open_exclusive_create(path.as_ref(), gctx, msg)?
            .into_outcome())
    }

    fn open_exclusive_create(
        &self,
        path: &Path,
        gctx: &GlobalContext,
        msg: &str,
    ) -> CargoResult<OpenedLock> {
        let (path, file) = self.open_create(path)?;
        let skip = acquire(gctx, msg, &path, &|| try_lock_exclusive(&file), &|| {
            lock_exclusive(&file)
        })?;
        Ok(OpenedLock { file, path, skip })
    }

    /// A non-blocking version of [`Filesystem::open_rw_exclusive_create`].
    ///
    /// Returns `None` if the operation would block due to another process
    /// holding the lock.
    pub fn try_open_rw_exclusive_create<P: AsRef<Path>>(
        &self,
        path: P,
    ) -> CargoResult<Option<FileLock>> {
        let (path, f) = self.open_create(path.as_ref())?;
        let attempt = try_acquire(&path, &|| try_lock_exclusive(&f))?;
        Ok(attempt.into_best_effort(path, f))
    }

    /// Opens read-only shared access to a file, returning the locked version of a file.
    ///
    /// This function will fail if `path` doesn't already exist, but if it does
    /// then it will acquire a shared lock on `path`. If the process must block
    /// waiting for the lock, the `msg` is printed to [`GlobalContext`].
    ///
    /// The returned file can be accessed to look at the path and also has read
    /// access to the underlying file. Any writes to the file will return an
    /// error.
    pub fn open_ro_shared<P>(
        &self,
        path: P,
        gctx: &GlobalContext,
        msg: &str,
    ) -> CargoResult<FileLock>
    where
        P: AsRef<Path>,
    {
        let path = self.root.join(path);
        let f = File::open(&path).with_context(|| format!("failed to open: {}", path.display()))?;
        acquire(gctx, msg, &path, &|| try_lock_shared(&f), &|| {
            lock_shared(&f)
        })?;
        Ok(FileLock { f: Some(f), path })
    }

    /// Opens read-only shared access to a file, returning the locked version of a file.
    ///
    /// Compared to [`Filesystem::open_ro_shared`], this will create the file
    /// (and any directories in the parent) if the file does not already
    /// exist.
    pub fn open_ro_shared_create<P: AsRef<Path>>(
        &self,
        path: P,
        gctx: &GlobalContext,
        msg: &str,
    ) -> CargoResult<FileLock> {
        Ok(self
            .open_shared_create(path.as_ref(), gctx, msg)?
            .into_best_effort())
    }

    /// Like [`Self::open_ro_shared_create`], preserving the reason for a skipped lock.
    pub(crate) fn open_ro_shared_create_with_outcome<P: AsRef<Path>>(
        &self,
        path: P,
        gctx: &GlobalContext,
        msg: &str,
    ) -> CargoResult<LockOpen> {
        Ok(self
            .open_shared_create(path.as_ref(), gctx, msg)?
            .into_outcome())
    }

    fn open_shared_create(
        &self,
        path: &Path,
        gctx: &GlobalContext,
        msg: &str,
    ) -> CargoResult<OpenedLock> {
        let (path, file) = self.open_create(path)?;
        let skip = acquire(gctx, msg, &path, &|| try_lock_shared(&file), &|| {
            lock_shared(&file)
        })?;
        Ok(OpenedLock { file, path, skip })
    }

    /// A non-blocking version of [`Filesystem::open_ro_shared_create`].
    ///
    /// Returns `None` if the operation would block due to another process
    /// holding the lock.
    pub fn try_open_ro_shared_create<P: AsRef<Path>>(
        &self,
        path: P,
    ) -> CargoResult<Option<FileLock>> {
        let (path, f) = self.open_create(path.as_ref())?;
        let attempt = try_acquire(&path, &|| try_lock_shared(&f))?;
        Ok(attempt.into_best_effort(path, f))
    }

    fn open_create(&self, path: &Path) -> CargoResult<(PathBuf, File)> {
        let path = self.root.join(path);
        let file = open_lock_file(&path)?;
        Ok((path, file))
    }
}

impl PartialEq<Path> for Filesystem {
    fn eq(&self, other: &Path) -> bool {
        self.root == other
    }
}

impl PartialEq<Filesystem> for Path {
    fn eq(&self, other: &Filesystem) -> bool {
        self == other.root
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnitAccess {
    Read,
    Write,
}

/// A single unit lock. The scheduler keeps the path once per physical key.
pub(crate) struct UnitGuard {
    file: File,
    access: UnitAccess,
    // The mount and implementation stay pinned by this open file.
    downgrade: std::sync::OnceLock<bool>,
}

impl UnitGuard {
    pub(crate) fn access(&self) -> UnitAccess {
        self.access
    }

    pub(crate) fn can_downgrade(&self) -> bool {
        self.access == UnitAccess::Write
            && *self
                .downgrade
                .get_or_init(|| supports_downgrade(&self.file))
    }

    fn downgrade_with(
        mut self,
        convert: impl FnOnce(&File) -> Result<(), TryLockError>,
    ) -> io::Result<Self> {
        match convert(&self.file) {
            Ok(()) => self.access = UnitAccess::Read,
            // No other writer can conflict with an exclusive holder.
            // Contention would mean that protection was interrupted.
            Err(TryLockError::WouldBlock) => return Err(io::ErrorKind::WouldBlock.into()),
            // The reviewed implementations allocate replacement state
            // before changing the lock. A failed request retains the writer.
            Err(TryLockError::Error(err)) => tracing::trace!(?err, "retaining unit writer"),
        }
        Ok(self)
    }

    fn new(file: File, access: UnitAccess) -> Self {
        Self {
            file,
            access,
            downgrade: Default::default(),
        }
    }

    /// Downgrade only when the conversion keeps competing writers excluded.
    /// Otherwise retain the writer. The returned guard records the actual access.
    pub(crate) fn try_downgrade(self) -> io::Result<Self> {
        #[expect(clippy::disallowed_methods, reason = "subprocess tests only")]
        if cfg!(debug_assertions)
            && std::env::var_os("__CARGO_TEST_UNIT_LOCK_DOWNGRADE_CONFLICT").is_some()
        {
            return self.downgrade_with(|_| Err(TryLockError::WouldBlock));
        }
        if self.can_downgrade() {
            self.downgrade_with(|file| try_unit_lock(file, UnitAccess::Read))
        } else {
            Ok(self)
        }
    }
}

impl Drop for UnitGuard {
    fn drop(&mut self) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let result = unit_flock(&self.file, libc::LOCK_UN);
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        let result = unlock(&self.file);
        if let Err(e) = result {
            tracing::warn!("failed to release unit lock: {e:?}");
        }
    }
}

pub(crate) enum UnitProbe {
    Acquired { guard: UnitGuard },
    Busy { blocker: UnitAccess },
    Skipped,
    Exhausted,
}

fn open_lock_file(path: &Path) -> CargoResult<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    opts.open(path)
        .or_else(|e| -> CargoResult<_> {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e.into());
            }
            paths::create_dir_all(path.parent().unwrap())?;
            Ok(opts.open(path)?)
        })
        .with_context(|| format!("failed to open: {}", path.display()))
}

/// Probe using a single descriptor. A failed writer can distinguish readers
/// from an exclusive holder by trying shared access on that same descriptor.
/// Release any such transient access before returning to the scheduler.
pub(crate) fn probe_unit(path: &Path, access: UnitAccess) -> CargoResult<UnitProbe> {
    tracing::trace!(?access, path = %path.display(), "probing unit lock");
    #[expect(clippy::disallowed_methods, reason = "subprocess tests only")]
    if cfg!(debug_assertions)
        && let Ok(pattern) = std::env::var("__CARGO_TEST_FILE_LOCKING_UNSUPPORTED")
    {
        let matches = match pattern.strip_suffix(":write") {
            Some(pattern) => {
                access == UnitAccess::Write && path.to_string_lossy().contains(pattern)
            }
            None => path.to_string_lossy().contains(&pattern),
        };
        if matches {
            return Ok(UnitProbe::Skipped);
        }
    }
    let file = match open_lock_file(path) {
        Ok(file) => file,
        Err(err) if process_exhausted(&err) => return Ok(UnitProbe::Exhausted),
        Err(err) => return Err(err),
    };
    let mount = LockMount::for_path(path);
    let attempt = try_acquire_on_mount(path, mount, &|| try_unit_lock(&file, access))?;
    Ok(match attempt {
        LockAttempt::Acquired => UnitProbe::Acquired {
            guard: UnitGuard::new(file, access),
        },
        LockAttempt::Skipped { .. } => UnitProbe::Skipped,
        LockAttempt::WouldBlock => {
            let blocker = if access == UnitAccess::Write {
                match try_acquire_on_mount(path, mount, &|| try_unit_lock(&file, UnitAccess::Read))?
                {
                    LockAttempt::Acquired => {
                        drop(UnitGuard::new(file, UnitAccess::Read));
                        UnitAccess::Read
                    }
                    LockAttempt::Skipped { .. } => return Ok(UnitProbe::Skipped),
                    LockAttempt::WouldBlock => UnitAccess::Write,
                }
            } else {
                UnitAccess::Write
            };
            UnitProbe::Busy { blocker }
        }
    })
}

fn process_exhausted(err: &anyhow::Error) -> bool {
    let Some(error) = err.downcast_ref::<std::io::Error>() else {
        return false;
    };
    #[cfg(unix)]
    return error.raw_os_error() == Some(libc::EMFILE);
    #[cfg(windows)]
    return error.raw_os_error()
        == Some(windows_sys::Win32::Foundation::ERROR_TOO_MANY_OPEN_FILES as i32);
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn flock_filesystem(file: &File) -> Option<u32> {
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;

    // A filesystem's regular file operations need not apply to special
    // files opened through the same mount.
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut stat = MaybeUninit::uninit();
    // SAFETY: the descriptor stays open and fstatfs64 initializes stat on success.
    unsafe {
        if libc::fstatfs64(file.as_raw_fd(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        Some(stat.assume_init().f_type as u32)
    }
}

/// The generic Linux flock implementation replaces the lock under
/// flc_lock. A filesystem can override it, so check the open descriptor
/// and limit conversion to the implementations we know.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn supports_downgrade(file: &File) -> bool {
    use std::ffi::CStr;
    use std::mem::MaybeUninit;
    use std::sync::LazyLock;

    static SUPPORTED: LazyLock<bool> = LazyLock::new(|| {
        let mut name = MaybeUninit::uninit();
        // SAFETY: uname initializes the structure, including a NUL-terminated
        // release string, on success.
        unsafe {
            if libc::uname(name.as_mut_ptr()) != 0 {
                return false;
            }
            let name = name.assume_init();
            CStr::from_ptr(name.release.as_ptr())
                .to_str()
                .is_ok_and(supports_flock_release)
        }
    });
    *SUPPORTED
        && flock_filesystem(file).is_some_and(|kind| {
            supports_flock_filesystem(kind, || std::fs::read_to_string("/sys/module/zfs/version"))
        })
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn supports_downgrade(_file: &File) -> bool {
    false
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn supports_flock_filesystem(kind: u32, zfs_version: impl FnOnce() -> io::Result<String>) -> bool {
    // OpenZFS ships separately from the kernel. Its regular files use
    // generic flock on these releases. Check while the mount is pinned.
    const ZFS_SUPER_MAGIC: u32 = 0x2fc12fc1;
    if kind == ZFS_SUPER_MAGIC {
        return zfs_version().is_ok_and(|version| supports_zfs_release(&version));
    }

    // ext2, ext3 and ext4 use the same magic number.
    const XFS_SUPER_MAGIC: u32 = 0x58465342;
    [
        libc::EXT4_SUPER_MAGIC as u32,
        libc::BTRFS_SUPER_MAGIC as u32,
        libc::TMPFS_MAGIC as u32,
        XFS_SUPER_MAGIC,
    ]
    .contains(&kind)
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn supports_flock_release(release: &str) -> bool {
    // Prerelease kernels can predate the reviewed version. Packaging can
    // include the candidate number in a longer component (e.g. 060800rc4).
    let version = match release.split_once(['-', '+']) {
        Some((version, suffix)) => {
            let suffix = suffix.to_ascii_lowercase();
            if !suffix.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !suffix
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._+".contains(&c))
                || suffix.split(['-', '.', '_', '+']).any(|part| {
                    // A development kernel can still identify itself by
                    // the last release during the next merge window.
                    part.starts_with("rc")
                        || part.starts_with("next")
                        || part.strip_prefix('g').is_some_and(|hash| {
                            !hash.is_empty() && hash.bytes().all(|c| c.is_ascii_hexdigit())
                        })
                })
                || suffix.as_bytes().windows(4).any(|s| {
                    s[0].is_ascii_digit() && s[1..].starts_with(b"rc") && s[3].is_ascii_digit()
                })
            {
                return false;
            }
            version
        }
        None => release,
    };
    let component = |s: &str| {
        if s.len() > 1 && s.starts_with('0') || !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse::<u32>().ok()
    };
    let mut parts = version.splitn(3, '.');
    let major = parts.next().and_then(component);
    let minor = parts.next().and_then(component);
    parts.next().and_then(component).is_some()
        && matches!(
            (major, minor),
            (Some(5), Some(10..=19)) | (Some(6), Some(0..=19)) | (Some(7), Some(0..=3))
        )
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn supports_zfs_release(release: &str) -> bool {
    // Accept the numeric packaging revision, but not a prerelease.
    let mut parts = release.trim().splitn(2, '-');
    matches!(
        parts.next(),
        Some("2.4.0" | "2.4.1" | "2.4.2" | "2.4.3" | "2.4.4" | "2.4.5")
    ) && parts
        .next()
        .is_none_or(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn try_acquire(
    path: &Path,
    lock_try: &dyn Fn() -> Result<(), TryLockError>,
) -> CargoResult<LockAttempt> {
    try_acquire_on_mount(path, LockMount::for_path(path), lock_try)
}

fn try_acquire_on_mount(
    path: &Path,
    mount: LockMount,
    lock_try: &dyn Fn() -> Result<(), TryLockError>,
) -> CargoResult<LockAttempt> {
    // File locking on Unix is currently implemented via `flock`, which is known
    // to be broken on NFS. We could in theory just ignore errors that happen on
    // NFS, but apparently the failure mode [1] for `flock` on NFS is **blocking
    // forever**, even if the "non-blocking" flag is passed!
    //
    // As a result, we just skip all file locks entirely on NFS mounts. That
    // should avoid calling any `flock` functions at all, and it wouldn't work
    // there anyway.
    //
    // [1]: https://github.com/rust-lang/cargo/issues/2615
    if mount == LockMount::Nfs {
        tracing::debug!("{path:?} appears to be an NFS mount, not trying to lock");
        return Ok(LockAttempt::Skipped {
            reason: LockSkipReason::NfsFile,
        });
    }

    match lock_try() {
        Ok(()) => Ok(LockAttempt::Acquired),

        // In addition to ignoring NFS which is commonly not working we also
        // just ignore locking on filesystems that look like they don't
        // implement file locking.
        Err(TryLockError::Error(e)) if error_unsupported(&e) => Ok(LockAttempt::Skipped {
            reason: LockSkipReason::UnsupportedOperation,
        }),

        Err(TryLockError::Error(e)) => {
            let e = anyhow::Error::from(e);
            let cx = format!("failed to lock file: {}", path.display());
            Err(e.context(cx))
        }

        Err(TryLockError::WouldBlock) => Ok(LockAttempt::WouldBlock),
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn try_unit_lock(file: &File, access: UnitAccess) -> Result<(), TryLockError> {
    let operation = match access {
        UnitAccess::Read => libc::LOCK_SH,
        UnitAccess::Write => libc::LOCK_EX,
    };
    unit_flock(file, operation | libc::LOCK_NB).map_err(|err| {
        if err.kind() == io::ErrorKind::WouldBlock {
            TryLockError::WouldBlock
        } else {
            TryLockError::Error(err)
        }
    })
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn try_unit_lock(file: &File, access: UnitAccess) -> Result<(), TryLockError> {
    match access {
        UnitAccess::Read => try_lock_shared(file),
        UnitAccess::Write => try_lock_exclusive(file),
    }
}

/// Acquires a lock on a file in a "nice" manner.
///
/// Almost all long-running blocking actions in Cargo have a status message
/// associated with them as we're not sure how long they'll take. Whenever a
/// conflicted file lock happens, this is the case (we're not sure when the lock
/// will be released).
///
/// This function will acquire the lock on a `path`, printing out a nice message
/// to the console if we have to wait for it. It will first attempt to use `try`
/// to acquire a lock on the crate, and in the case of contention it will emit a
/// status message based on `msg` to [`GlobalContext`]'s shell, and then use `block` to
/// block waiting to acquire a lock.
///
/// Returns a reason only when the initial probe skipped locking. A failed
/// wait is always an error, even when the wait reports unsupported locking.
fn acquire(
    gctx: &GlobalContext,
    msg: &str,
    path: &Path,
    lock_try: &dyn Fn() -> Result<(), TryLockError>,
    lock_block: &dyn Fn() -> io::Result<()>,
) -> CargoResult<Option<LockSkipReason>> {
    // Ensure `shell` is not already in use,
    // regardless of whether we hit contention or not
    gctx.debug_assert_shell_not_borrowed();
    match try_acquire(path, lock_try)? {
        LockAttempt::Acquired => return Ok(None),
        LockAttempt::Skipped { reason } => return Ok(Some(reason)),
        LockAttempt::WouldBlock => {}
    }

    let msg = if gctx.extra_verbose() {
        format!("waiting for file lock on {} ({})", msg, path.display())
    } else {
        format!("waiting for file lock on {}", msg)
    };

    gctx.shell()
        .status_with_color("Blocking", &msg, &style::NOTE)?;

    lock_block().with_context(|| format!("failed to lock file: {}", path.display()))?;
    Ok(None)
}

#[cfg(all(target_os = "linux", not(target_env = "musl")))]
pub fn is_on_nfs_mount(path: &Path) -> bool {
    use std::ffi::CString;
    use std::mem;
    use std::os::unix::prelude::*;

    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };

    unsafe {
        let mut buf: libc::statfs = mem::zeroed();
        let r = libc::statfs(path.as_ptr(), &mut buf);

        r == 0 && buf.f_type as u32 == libc::NFS_SUPER_MAGIC as u32
    }
}

#[cfg(any(not(target_os = "linux"), target_env = "musl"))]
pub fn is_on_nfs_mount(_path: &Path) -> bool {
    false
}

#[cfg(unix)]
fn error_unsupported(err: &std::io::Error) -> bool {
    match err.raw_os_error() {
        // Unfortunately, depending on the target, these may or may not be the same.
        // For targets in which they are the same, the duplicate pattern causes a warning.
        #[allow(unreachable_patterns)]
        Some(libc::ENOTSUP | libc::EOPNOTSUPP) => true,
        Some(libc::ENOSYS) => true,
        _ => err.kind() == std::io::ErrorKind::Unsupported,
    }
}

#[cfg(windows)]
fn error_unsupported(err: &std::io::Error) -> bool {
    use windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION;
    match err.raw_os_error() {
        Some(code) if code == ERROR_INVALID_FUNCTION as i32 => true,
        _ => err.kind() == std::io::ErrorKind::Unsupported,
    }
}

// Keep acquisition, conversion and release on the same primitive. The
// standard library does not specify locking an already locked descriptor.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn unit_flock(file: &File, operation: libc::c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: file keeps the descriptor open for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

// This is the one place allowed to call `std::fs::File` lock methods.
// Everything else goes through this shim.
#[cfg(not(target_os = "solaris"))]
#[expect(
    clippy::disallowed_methods,
    reason = "the OS doesn't need the fcntl shim"
)]
mod imp {
    use super::*;

    pub fn try_lock_exclusive(file: &File) -> Result<(), TryLockError> {
        file.try_lock()
    }

    pub fn lock_exclusive(file: &File) -> io::Result<()> {
        file.lock()
    }

    pub fn try_lock_shared(file: &File) -> Result<(), TryLockError> {
        file.try_lock_shared()
    }

    pub fn lock_shared(file: &File) -> io::Result<()> {
        file.lock_shared()
    }

    pub fn unlock(file: &File) -> io::Result<()> {
        file.unlock()
    }
}

#[cfg(target_os = "solaris")]
mod imp {
    use std::mem;
    use std::os::unix::io::AsRawFd;

    use super::*;

    pub fn try_lock_exclusive(file: &File) -> Result<(), TryLockError> {
        match fcntl_lock(file, libc::F_WRLCK, libc::F_SETLK) {
            Ok(()) => Ok(()),
            Err(e) if is_would_block(&e) => Err(TryLockError::WouldBlock),
            Err(e) => Err(TryLockError::Error(e)),
        }
    }

    pub fn lock_exclusive(file: &File) -> io::Result<()> {
        fcntl_lock(file, libc::F_WRLCK, libc::F_SETLKW)
    }

    pub fn try_lock_shared(file: &File) -> Result<(), TryLockError> {
        match fcntl_lock(file, libc::F_RDLCK, libc::F_SETLK) {
            Ok(()) => Ok(()),
            Err(e) if is_would_block(&e) => Err(TryLockError::WouldBlock),
            Err(e) => Err(TryLockError::Error(e)),
        }
    }

    pub fn lock_shared(file: &File) -> io::Result<()> {
        fcntl_lock(file, libc::F_RDLCK, libc::F_SETLKW)
    }

    pub fn unlock(file: &File) -> io::Result<()> {
        fcntl_lock_raw(file, libc::F_UNLCK, libc::F_SETLK)
    }

    fn fcntl_lock(file: &File, lock_type: libc::c_short, cmd: libc::c_int) -> io::Result<()> {
        fcntl_lock_raw(file, lock_type, cmd)
    }

    fn fcntl_lock_raw(file: &File, lock_type: libc::c_short, cmd: libc::c_int) -> io::Result<()> {
        let mut lock = flock_for_whole_file(lock_type);
        loop {
            let result = unsafe { libc::fcntl(file.as_raw_fd(), cmd, &mut lock) };
            if result != -1 {
                return Ok(());
            }

            let error = io::Error::last_os_error();
            if cmd == libc::F_SETLKW && error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
    }

    fn flock_for_whole_file(lock_type: libc::c_short) -> libc::flock {
        let mut lock = unsafe { mem::zeroed::<libc::flock>() };
        lock.l_type = lock_type;
        lock.l_whence = libc::SEEK_SET as libc::c_short;
        lock.l_start = 0;
        lock.l_len = 0;
        lock
    }

    fn is_would_block(error: &io::Error) -> bool {
        matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN))
            || error.kind() == io::ErrorKind::WouldBlock
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use cargo_util_terminal::Shell;

    pub(crate) fn context(root: &Path) -> GlobalContext {
        let mut gctx = GlobalContext::new(Shell::new(), root.to_owned(), root.join("home"));
        gctx.set_search_stop_path(root);
        // Workspace fixtures need the selected compiler, but must not
        // inherit Cargo configuration or build directory overrides.
        let mut env = cargo_util::collections::HashMap::default();
        if let Ok(rustc) = gctx.get_env("RUSTC") {
            env.insert("RUSTC".to_string(), rustc.to_owned());
        }
        gctx.set_env(env);
        gctx
    }

    /// Contention tests require a filesystem that implements file locking.
    pub(crate) fn locking_supported(root: &Path) -> bool {
        let file = tempfile::NamedTempFile::new_in(root).unwrap();
        match try_acquire(file.path(), &|| imp::try_lock_exclusive(file.as_file())).unwrap() {
            LockAttempt::Acquired => true,
            LockAttempt::Skipped { .. } => {
                eprintln!("file locking is unavailable in {}", root.display());
                false
            }
            LockAttempt::WouldBlock => panic!("a private lock is already held"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cargo_util_terminal::Shell;
    use std::cell::Cell;
    use std::fs;

    #[test]
    fn directory_lock_compatibility_helpers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Filesystem::new(tmp.path().to_owned());
        let gctx = test_support::context(tmp.path());
        let path = tmp.path().join("lock");
        for reason in [
            LockSkipReason::NfsFile,
            LockSkipReason::UnsupportedOperation,
        ] {
            let opened = OpenedLock {
                file: File::create(&path).unwrap(),
                path: path.clone(),
                skip: Some(reason),
            };
            assert_eq!(opened.into_best_effort().path(), path);
            let attempt = LockAttempt::Skipped { reason };
            assert_eq!(
                attempt
                    .into_best_effort(path.clone(), File::open(&path).unwrap())
                    .unwrap()
                    .path(),
                path
            );
        }
        if !test_support::locking_supported(tmp.path()) {
            return;
        }
        let shared = dir
            .open_ro_shared_create("lock", &gctx, "build directory")
            .unwrap();
        assert_eq!(shared.path(), path);
        assert_eq!(
            dir.open_ro_shared("lock", &gctx, "build directory")
                .unwrap()
                .path(),
            path
        );
        assert!(dir.try_open_ro_shared_create("lock").unwrap().is_some());
        // Solaris uses process-wide fcntl locks.
        if !cfg!(target_os = "solaris") {
            assert!(dir.try_open_rw_exclusive_create("lock").unwrap().is_none());
        }
        drop(shared);
        let exclusive = dir
            .open_rw_exclusive_create("lock", &gctx, "build directory")
            .unwrap();
        if !cfg!(target_os = "solaris") {
            assert!(dir.try_open_ro_shared_create("lock").unwrap().is_none());
        }
        drop(exclusive);
        assert!(dir.try_open_rw_exclusive_create("lock").unwrap().is_some());
    }

    #[test]
    fn directory_lock_contention_preserves_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        if LockMount::for_path(tmp.path()) == LockMount::Nfs {
            return;
        }
        for verbose in [0, 2] {
            let path = tmp.path().join("lock");
            let log = tmp.path().join("stderr");
            let mut gctx = test_support::context(tmp.path());
            gctx.configure(verbose, false, None, false, false, false, &None, &[], &[])
                .unwrap();
            *gctx.shell() = Shell::from_write(Box::new(File::create(&log).unwrap()));
            let file = File::create(&path).unwrap();
            let waits = Cell::new(0);
            let wait = || {
                waits.set(waits.get() + 1);
                Ok(())
            };
            let label = "artifact directory";
            assert_eq!(
                acquire(&gctx, label, &path, &|| Ok(()), &wait).unwrap(),
                None
            );
            assert_eq!(waits.get(), 0);
            assert!(fs::read(&log).unwrap().is_empty());
            let skip = acquire(
                &gctx,
                label,
                &path,
                &|| Err(TryLockError::WouldBlock),
                &wait,
            )
            .unwrap();
            assert_eq!(waits.get(), 1);
            let stderr = fs::read_to_string(&log).unwrap();
            assert_eq!(stderr.lines().count(), 1);
            assert!(stderr.contains("Blocking waiting for file lock on artifact directory"));
            assert_eq!(
                stderr.contains(&format!("({})", path.display())),
                verbose == 2
            );
            assert!(matches!(
                OpenedLock { file, path, skip }.into_outcome(),
                LockOpen::Acquired { .. }
            ));
        }
    }

    #[test]
    fn directory_lock_open_and_permission_errors() {
        let tmp = tempfile::tempdir().unwrap();
        if LockMount::for_path(tmp.path()) == LockMount::Nfs {
            return;
        }
        let dir = Filesystem::new(tmp.path().to_owned());
        let gctx = test_support::context(tmp.path());
        let err = dir
            .open_rw_exclusive_create_with_outcome(".", &gctx, "build directory")
            .err()
            .unwrap();
        assert!(err.to_string().contains(&tmp.path().display().to_string()));
        let path = tmp.path().join("lock");
        let denied = || Err(TryLockError::Error(io::ErrorKind::PermissionDenied.into()));
        let err =
            acquire(&gctx, "build directory", &path, &denied, &|| unreachable!()).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("failed to lock file: {}", path.display())
        );
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn directory_lock_skipped_after_open() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("lock");
        let file = File::create(&path).unwrap();
        let attempt =
            try_acquire_on_mount(&path, LockMount::Nfs, &|| panic!("probe on NFS")).unwrap();
        let LockAttempt::Skipped { reason } = attempt else {
            panic!("expected skip")
        };
        let opened = OpenedLock {
            file,
            path,
            skip: Some(reason),
        };
        let LockOpen::Skipped {
            skipped: SkippedLock::NfsFile { _file: file },
        } = opened.into_outcome()
        else {
            panic!("expected retained NFS file");
        };
        file.metadata().unwrap();
    }

    #[test]
    fn directory_lock_unsupported_after_contention() {
        let tmp = tempfile::tempdir().unwrap();
        if LockMount::for_path(tmp.path()) == LockMount::Nfs {
            return;
        }
        let path = tmp.path().join("lock");
        let gctx = test_support::context(tmp.path());
        *gctx.shell() = Shell::from_write(Box::new(io::sink()));
        let err = acquire(
            &gctx,
            "build directory",
            &path,
            &|| Err(TryLockError::WouldBlock),
            &|| Err(io::ErrorKind::Unsupported.into()),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("failed to lock file: {}", path.display())
        );
        assert_eq!(
            err.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn directory_lock_unsupported_operation() {
        let tmp = tempfile::tempdir().unwrap();
        if LockMount::for_path(tmp.path()) == LockMount::Nfs {
            return;
        }
        let path = tmp.path().join("lock");
        let file = File::create(&path).unwrap();
        let gctx = test_support::context(tmp.path());
        let unsupported = || Err(TryLockError::Error(io::ErrorKind::Unsupported.into()));
        let skip = acquire(&gctx, "build directory", &path, &unsupported, &|| {
            panic!("unexpected wait")
        })
        .unwrap();
        let opened = OpenedLock { file, path, skip };
        let LockOpen::Skipped {
            skipped: SkippedLock::UnsupportedOperation { _file: file },
        } = opened.into_outcome()
        else {
            panic!("expected retained file without a lock");
        };
        file.metadata().unwrap();
    }

    #[test]
    fn downgrade_cannot_retain_a_contended_writer() {
        let dir = tempfile::tempdir().unwrap();
        if !test_support::locking_supported(dir.path()) {
            return;
        }
        let path = dir.path().join("lock");
        let writer = || {
            let UnitProbe::Acquired { guard } = probe_unit(&path, UnitAccess::Write).unwrap()
            else {
                panic!("expected exclusive unit access");
            };
            guard
        };
        let guard = writer()
            .downgrade_with(|_| Err(TryLockError::Error(io::ErrorKind::Unsupported.into())))
            .unwrap();
        assert_eq!(guard.access(), UnitAccess::Write);
        let error = guard
            .downgrade_with(|_| Err(TryLockError::WouldBlock))
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        drop(writer());
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn downgrade_requires_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = tempfile::tempfile_in(dir.path()).unwrap();
        assert!(flock_filesystem(&file).is_some());
        assert!(flock_filesystem(&File::open(dir.path()).unwrap()).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dropping_skipped_file_does_not_unlock() {
        let tmp = tempfile::tempdir().unwrap();
        if !test_support::locking_supported(tmp.path()) {
            return;
        }
        for reason in [
            LockSkipReason::NfsFile,
            LockSkipReason::UnsupportedOperation,
        ] {
            let dir = Filesystem::new(tmp.path().to_owned());
            let path = tmp.path().join("lock");
            // A duplicate keeps the same flock alive unless drop explicitly unlocks it.
            let file = File::create(&path).unwrap();
            imp::try_lock_exclusive(&file).unwrap();
            let duplicate = file.try_clone().unwrap();
            let opened = OpenedLock {
                file,
                path,
                skip: Some(reason),
            };
            drop(opened.into_outcome());
            assert!(dir.try_open_ro_shared_create("lock").unwrap().is_none());
            imp::unlock(&duplicate).unwrap();
            assert!(dir.try_open_ro_shared_create("lock").unwrap().is_some());
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn flock_filesystem_allowlist() {
        let supported = |kind| supports_flock_filesystem(kind, || panic!("unexpected ZFS query"));
        for kind in [0xef53, 0x9123683e, 0x01021994, 0x58465342] {
            assert!(supported(kind), "{kind:#x}");
        }
        for kind in [
            0,
            libc::NFS_SUPER_MAGIC as u32,
            libc::FUSE_SUPER_MAGIC as u32,
            libc::OVERLAYFS_SUPER_MAGIC as u32,
        ] {
            assert!(!supported(kind), "{kind:#x}");
        }
        assert!(supports_flock_filesystem(0x2fc12fc1, || Ok(
            "2.4.5-1".to_owned()
        )));
        assert!(!supports_flock_filesystem(0x2fc12fc1, || Ok(
            "2.3.0".to_owned()
        )));
        assert!(!supports_flock_filesystem(0x2fc12fc1, || Err(
            io::ErrorKind::NotFound.into()
        )));
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn flock_release_ranges() {
        for release in [
            "5.10.0",
            "5.14.0-427.13.1.el9_4.x86_64",
            "5.19.17",
            "6.0.0",
            "6.8.0-45-generic",
            "6.12.38+deb13-amd64",
            "6.12.38+deb13-sparc64",
            "6.18.42-local",
            "7.3.7",
        ] {
            assert!(supports_flock_release(release), "{release}");
        }
        for release in [
            "",
            "5.9.0",
            "5.20.1",
            "6.10",
            "6..2",
            "7.3.",
            "7.3.0-rc1",
            "7.3.0-00123-gabcdef0",
            "6.18.0-0.rc2.1",
            "6.8.0-060800rc4-generic",
            "6.12.0-RC3",
            "6.12.38+rc3",
            "6.12.38+",
            "6.17.0-next-20250714",
            "6.12.0-linux-next",
            "6.12.1- ",
            "6.12.1-",
            "6.12.1--",
            "6.6.87.2-microsoft-standard-WSL2",
            "6.12.4294967296",
            "06.12.1",
            "6.012.1",
            "+6.12.1",
            "7.3.1x",
            "7.4.0",
            "8.0.0",
        ] {
            assert!(!supports_flock_release(release), "{release}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn lock_errors_keep_process_exhaustion_distinct() {
        #[cfg(unix)]
        let codes = [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS];
        #[cfg(unix)]
        let exhausted = libc::EMFILE;
        #[cfg(windows)]
        use windows_sys::Win32::Foundation::{
            ERROR_CALL_NOT_IMPLEMENTED, ERROR_INVALID_FUNCTION, ERROR_TOO_MANY_OPEN_FILES,
        };
        #[cfg(windows)]
        let codes = [
            ERROR_INVALID_FUNCTION as i32,
            ERROR_CALL_NOT_IMPLEMENTED as i32,
        ];
        #[cfg(windows)]
        let exhausted = ERROR_TOO_MANY_OPEN_FILES as i32;

        for code in codes {
            let error = io::Error::from_raw_os_error(code);
            assert!(error_unsupported(&error));
            assert!(!process_exhausted(&error.into()));
        }
        let error = io::Error::from_raw_os_error(exhausted);
        assert!(!error_unsupported(&error));
        assert!(process_exhausted(
            &anyhow::Error::new(error).context("opening lock")
        ));
        #[cfg(unix)]
        assert!(!process_exhausted(
            &io::Error::from_raw_os_error(libc::ENFILE).into()
        ));
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn unit_writer_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        if !test_support::locking_supported(dir.path()) {
            return;
        }
        let path = dir.path().join("unit");
        let UnitProbe::Acquired { guard } = probe_unit(&path, UnitAccess::Write).unwrap() else {
            panic!("expected exclusive unit access");
        };
        let reader = File::open(&path).unwrap();
        let writer = File::options().read(true).write(true).open(&path).unwrap();
        let blocked = |result| assert!(matches!(result, Err(TryLockError::WouldBlock)));
        blocked(imp::try_lock_shared(&reader));
        blocked(imp::try_lock_exclusive(&writer));

        let guard = guard.try_downgrade().unwrap();
        let access = guard.access();
        assert_eq!(access == UnitAccess::Read, supports_downgrade(&guard.file));
        match access {
            UnitAccess::Read => {
                imp::try_lock_shared(&reader).unwrap();
                imp::unlock(&reader).unwrap();
            }
            UnitAccess::Write => {
                eprintln!("unit lock downgrade unavailable here, testing retained writer");
                blocked(imp::try_lock_shared(&reader));
            }
        }
        blocked(imp::try_lock_exclusive(&writer));
        drop(guard);
        imp::try_lock_exclusive(&writer).unwrap();
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn zfs_release_ranges() {
        for release in ["2.4.0", "2.4.3-1", "2.4.5-1\n"] {
            assert!(supports_zfs_release(release), "{release}");
        }
        for release in [
            "",
            "2.3.8",
            "2.4",
            "2.4.5rc1",
            "2.4.5-rc1",
            "2.4.5-0ubuntu1",
            "2.4.5-",
            "2.4.6",
            "2.4.50",
            "2.5.0",
        ] {
            assert!(!supports_zfs_release(release), "{release}");
        }
    }
}
