use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail, ensure};
use blake3::Hash;
use cargo_util::paths::create_dir_all;
use serde::{Deserialize, Serialize};
use tracing::{instrument, trace};

use crate::CargoResult;
use crate::shared_storage::{layout::SharedStorageLayout, locking};

/// Bump for incompatible layout or locking changes. A new version starts
/// cold and repopulates from verified inputs. Never move data from a sibling
/// directory, whose writers and collectors may still be active.
pub const VERSION: &str = "v2";

// Bound metadata independently of the size of the artifacts themselves.
const MAX_METADATA: u64 = 64 << 20;

/// Failed I/O is reported separately so it never authorizes repair.
#[derive(Debug)]
pub(crate) enum Lookup<T> {
    Missing,
    Invalid,
    Verified(T),
}

enum Installation {
    Created,
    Existing,
}

pub struct SharedStorage {
    layout: SharedStorageLayout,
    // Hold through build manifest publication, including intermediate staging.
    _pin: File,
    /// Forces hardlinks instead of reflinks to make testing easier.
    /// Enabled when __CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK=1
    force_hardlink: bool,
}

impl SharedStorage {
    #[cfg(test)]
    pub(super) fn for_test(dir: &Path) -> Self {
        let mut storage = Self::new(dir.join("storage"), dir).unwrap();
        // A parallel test can fork while a reflink destination is open for
        // writing. Its inherited descriptor would prevent a Linux read lease.
        storage.force_hardlink = true;
        storage
    }

    pub fn new(root: PathBuf, build_dir: &Path) -> CargoResult<Self> {
        create_dir_all(&root)?;

        ensure!(root.symlink_metadata()?.is_dir(), "invalid storage root");
        if !is_same_filesystem(&root, build_dir).unwrap_or(false) {
            bail!("object storage and build-dir are on different file systems")
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "testing only, no reason for config support"
        )]
        let force_hardlink =
            std::env::var_os("__CARGO_TEST_SHARED_STORAGE_FORCE_HARDLINK").is_some();

        let layout = SharedStorageLayout::new(&root);
        Ok(Self {
            _pin: locking::lock(&layout.gc_lock, crate::util::flock::lock_shared)?,
            layout,
            force_hardlink,
        })
    }

    pub fn insert_or_dedup_out_dir(&self, out_dir: &Path) -> CargoResult<String> {
        ensure!(
            out_dir.symlink_metadata()?.is_dir(),
            "expected output directory `{}`",
            out_dir.display()
        );
        let entries = walkdir::WalkDir::new(out_dir)
            .follow_root_links(false)
            .into_iter()
            .map(|entry| entry.map_err(io::Error::from));
        self.insert_tree(out_dir, entries)
    }

    fn insert_tree(
        &self,
        out_dir: &Path,
        entries: impl Iterator<Item = io::Result<walkdir::DirEntry>>,
    ) -> CargoResult<String> {
        let mut objects = BTreeMap::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("failed to walk `{}`", out_dir.display()))?;
            if entry.file_type().is_dir() {
                continue;
            }
            ensure!(
                entry.file_type().is_file(),
                "unsupported output `{}`",
                entry.path().display()
            );
            let path = entry.path().strip_prefix(out_dir)?.to_path_buf();
            ensure!(
                valid_relative_path(&path),
                "invalid output path `{}`",
                path.display()
            );
            let hash = self.insert_or_dedup_file(entry.path())?.to_string();
            trace!(path = ?entry.path(), hash, "inserted file into object storage");
            objects.insert(path, hash);
        }
        self.store_output(objects)
    }

    /// Rustdoc JSON targets can share a directory. Publish only the declared file.
    pub(super) fn insert_output_file(&self, path: &Path) -> CargoResult<String> {
        let name = PathBuf::from(path.file_name().unwrap());
        ensure!(
            valid_relative_path(&name)
                && path.parent().unwrap().symlink_metadata()?.is_dir()
                && path.symlink_metadata()?.is_file(),
            "invalid output `{}`",
            path.display()
        );
        let hash = self.insert_or_dedup_file(path)?.to_string();
        self.store_output(BTreeMap::from([(name, hash)]))
    }

    fn store_output(&self, objects: BTreeMap<PathBuf, String>) -> CargoResult<String> {
        // All eligible compiler modes produce at least one output.
        ensure!(!objects.is_empty(), "no compiler outputs to store");
        let buf = serde_json::to_vec(&UnitOutputEntry { objects })?;
        let digest = self.store_bytes(&buf)?;
        Ok(digest.to_string())
    }

    /// Publish immutable metadata without replacing a concurrent winner.
    fn store_bytes(&self, bytes: &[u8]) -> CargoResult<Hash> {
        ensure!(
            bytes.len() as u64 <= MAX_METADATA,
            "oversized storage metadata"
        );
        let digest = blake3::hash(bytes);
        self.install(digest, |staged| {
            File::create_new(staged)?.write_all(bytes)?;
            Ok(())
        })?;
        Ok(digest)
    }

    pub fn save_build_outputs(&self, hashes: &BTreeSet<String>) -> CargoResult<()> {
        let manifest = BuildManifest {
            unit_outputs: hashes.clone(),
        };

        let output = serde_json::to_vec(&manifest)?;

        let hash = self.store_bytes(&output)?.to_hex();
        let usage = self.layout.build_index_entry(&hash);
        let parent = usage.parent().unwrap();
        for directory in [&self.layout.build_index, parent] {
            create_dir_all(directory)?;
            ensure!(
                directory.symlink_metadata()?.is_dir(),
                "invalid build index directory `{}`",
                directory.display()
            );
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .to_string();

        // Replace the timestamp entry itself without following symlinks.
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(now.as_bytes())?;
        file.persist(usage)?;

        Ok(())
    }

    pub fn unit_output_exists(&self, hash: &str) -> bool {
        Hash::from_hex(hash)
            .is_ok_and(|digest| matches!(self.verify_unit_output(digest), Ok(Lookup::Verified(_))))
    }

    pub(crate) fn verify_unit_output(&self, digest: Hash) -> CargoResult<Lookup<UnitOutputEntry>> {
        let mut bytes = Vec::new();
        match self.read_object(digest, |file| {
            file.take(MAX_METADATA + 1).read_to_end(&mut bytes)
        })? {
            Lookup::Missing => return Ok(Lookup::Missing),
            Lookup::Invalid => return Ok(Lookup::Invalid),
            Lookup::Verified(_) => {}
        }
        if bytes.len() as u64 > MAX_METADATA || blake3::hash(&bytes) != digest {
            return Ok(Lookup::Invalid);
        }
        let Some(entry) = UnitOutputEntry::decode(&bytes) else {
            return Ok(Lookup::Invalid);
        };
        for member in entry.objects.values() {
            let Ok(hash) = Hash::from_hex(member) else {
                return Ok(Lookup::Invalid);
            };
            match self.verify_object(hash)? {
                Lookup::Missing => return Ok(Lookup::Missing),
                Lookup::Invalid => return Ok(Lookup::Invalid),
                Lookup::Verified(()) => {}
            }
        }
        Ok(Lookup::Verified(entry))
    }

    fn verify_object(&self, digest: Hash) -> CargoResult<Lookup<()>> {
        Ok(match self.read_object(digest, hash_file)? {
            Lookup::Verified(actual) if actual == digest => Lookup::Verified(()),
            Lookup::Verified(_) | Lookup::Invalid => Lookup::Invalid,
            Lookup::Missing => Lookup::Missing,
        })
    }

    fn read_object<T>(
        &self,
        digest: Hash,
        read: impl FnOnce(File) -> io::Result<T>,
    ) -> CargoResult<Lookup<T>> {
        let path = self.layout.object(&digest.to_hex());
        let open = || -> io::Result<Lookup<File>> {
            for dir in [&self.layout.objects, path.parent().unwrap()] {
                if !dir.symlink_metadata()?.is_dir() {
                    return Ok(Lookup::Invalid);
                }
            }
            if !path.symlink_metadata()?.is_file() {
                return Ok(Lookup::Invalid);
            }
            let mut options = File::options();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options.open(&path)?;
            if !file.metadata()?.is_file() {
                return Ok(Lookup::Invalid);
            }
            Ok(Lookup::Verified(file))
        };
        match open() {
            Ok(Lookup::Verified(file)) => read(file).map(Lookup::Verified),
            Ok(Lookup::Invalid) => Ok(Lookup::Invalid),
            Ok(Lookup::Missing) => Ok(Lookup::Missing),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Lookup::Missing),
            Err(err) => Err(err),
        }
        .with_context(|| format!("failed to verify `{}`", path.display()))
    }

    /// Inserts or deduplicates a file already in object storage.
    ///
    /// This function will prefer reflink if available on the current filesystem but fallback to
    /// hardlinking.
    fn insert_or_dedup_file(&self, path: &Path) -> CargoResult<Hash> {
        let hash = hash(path)?;
        let installation = self.install(hash, |staged| {
            if self.force_hardlink || reflink_copy::reflink(path, staged).is_err() {
                fs::hard_link(path, staged)?;
            }
            #[cfg(target_os = "linux")]
            ensure_no_writers(staged)?;
            Ok(())
        })?;
        if let Installation::Existing = installation {
            self.dedup(path, hash)?;
        }
        Ok(hash)
    }

    /// A hard link publishes a complete file atomically and never clobbers
    /// an existing path. Only the owner of the staging directory cleans it up.
    fn install(
        &self,
        digest: Hash,
        stage: impl FnOnce(&Path) -> CargoResult<()>,
    ) -> CargoResult<Installation> {
        let destination = self.layout.object(&digest.to_hex());
        match self.verify_object(digest)? {
            Lookup::Verified(()) => return Ok(Installation::Existing),
            Lookup::Invalid => bail!("invalid stored object at `{}`", destination.display()),
            Lookup::Missing => {}
        }
        create_dir_all(destination.parent().unwrap())?;
        create_dir_all(&self.layout.staging)?;
        ensure!(
            self.layout.staging.symlink_metadata()?.is_dir(),
            "invalid storage staging directory"
        );
        let dir = tempfile::tempdir_in(&self.layout.staging)?;
        let staged = dir.path().join("artifact");
        stage(&staged)?;
        let result = match fs::hard_link(&staged, &destination) {
            Ok(()) => Installation::Created,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => Installation::Existing,
            Err(err) => return Err(err.into()),
        };
        ensure!(
            matches!(self.verify_object(digest)?, Lookup::Verified(())),
            "invalid stored object at `{}`",
            destination.display()
        );
        Ok(result)
    }

    fn dedup(&self, path: &Path, digest: Hash) -> CargoResult<()> {
        let storage_path = &self.layout.object(&digest.to_hex());
        let metadata = path.metadata()?;
        let staging_dir = tempfile::Builder::new()
            .prefix(".object")
            .tempdir_in(path.parent().unwrap())?;
        let staged = staging_dir.path().join("artifact");
        if !self.force_hardlink && reflink_copy::reflink(storage_path, &staged).is_ok() {
            // Reflink creates a different inode so things like mtimes are not preserved
            // automatically, which causes issues with rebuild detection.
            std::fs::set_permissions(&staged, metadata.permissions())?;
            let times = std::fs::FileTimes::new()
                .set_accessed(metadata.accessed()?)
                .set_modified(metadata.modified()?);
            std::fs::set_times(&staged, times)?;
        } else {
            // A hard link cannot carry independent permissions or timestamps.
            // Keep the private copy if linking would change its metadata.
            let stored = storage_path.symlink_metadata()?;
            if stored.permissions() != metadata.permissions()
                || stored.modified()? != metadata.modified()?
            {
                return Ok(());
            }
            std::fs::hard_link(storage_path, &staged)?;
        }
        #[cfg(target_os = "linux")]
        ensure_no_writers(&staged)?;

        // Check the actual replacement in case the object changed since lookup.
        ensure!(
            staged.symlink_metadata()?.is_file() && hash(&staged)? == digest,
            "stored object changed during deduplication"
        );
        // A pipelined rustc invocation may already be reading this .rmeta file.
        // Rename the staged file into place so existing readers keep reading the
        // original file. On Windows, an open handle can prevent replacement.
        // If that happens, the rename fails and the original file stays in place.
        std::fs::rename(&staged, path)?;

        Ok(())
    }

    /// Close the fixture's last writer before publishing through a hardlink.
    #[cfg(test)]
    pub(super) fn write_test_output(path: PathBuf, contents: impl AsRef<[u8]>) {
        std::fs::write(&path, contents).unwrap();
        #[cfg(target_os = "linux")]
        {
            // Even a close-on-exec descriptor can still be held by a child
            // forked by another test until that child reaches exec.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while let Err(err) = ensure_no_writers(&path) {
                assert!(
                    err.kind() == ErrorKind::WouldBlock && std::time::Instant::now() < deadline,
                    "{}: {err}",
                    path.display()
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

#[instrument]
fn hash(path: &Path) -> CargoResult<Hash> {
    Ok(hash_file(File::open(path)?)?)
}

fn hash_file(file: File) -> io::Result<Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize())
}

/// Errors if we cannot get a read lease to a file (ensuring no writers)
///
/// On Linux we need this to avoid concurrency issues when deduplicating with reflinks.
/// During reflinking, there is a brief window where we hold a write lease to the file.
/// If during this period, another worker fork's (say to spawn a rustc process) that process
/// will inhierit the writable fd. This is problematic as we cannot execute a file that has a
/// writable fd which breaks things like executing build scripts.
#[cfg(target_os = "linux")]
fn ensure_no_writers(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    let file = File::open(path)?;
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn is_same_filesystem(dir1: &Path, dir2: &Path) -> std::io::Result<bool> {
    #[expect(
        clippy::disallowed_methods,
        reason = "testing only, no reason for config support"
    )]
    if std::env::var_os("__CARGO_TEST_SHARED_STORAGE_DIFFERENT_FILESYSTEM").is_some() {
        return Ok(false);
    }

    cfg_select! {
        unix => {
            use std::os::unix::fs::MetadataExt;
            let meta1 = std::fs::metadata(dir1)?;
            let meta2 = std::fs::metadata(dir2)?;
            Ok(meta1.dev() == meta2.dev())
        }
        windows => {
            use std::fs::OpenOptions;
            use std::os::windows::fs::OpenOptionsExt;
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
            };

            // FIXME: Ideally we use std if/when https://github.com/rust-lang/rust/issues/63010 is
            // stabilized
            fn volume_serial_number(path: &Path) -> std::io::Result<u32> {
                let file = OpenOptions::new()
                    .access_mode(0)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(path)?;
                let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
                if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(info.dwVolumeSerialNumber)
            }

            Ok(volume_serial_number(dir1)? == volume_serial_number(dir2)?)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitOutputEntry {
    pub objects: BTreeMap<PathBuf, String>,
}

impl UnitOutputEntry {
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let entry: Self = serde_json::from_slice(bytes).ok()?;
        // Cargo writes a sorted map. Round-tripping rejects duplicate keys,
        // including names that Path compares equal after normalization.
        if serde_json::to_vec(&entry).ok()? != bytes {
            return None;
        }
        if entry.objects.is_empty() {
            return None;
        }
        for (path, hash) in &entry.objects {
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            {
                return None;
            }
            if !valid_relative_path(path)
                || path
                    .ancestors()
                    .skip(1)
                    .any(|dir| entry.objects.contains_key(dir))
            {
                return None;
            }
        }
        Some(entry)
    }
}

fn valid_relative_path(path: &Path) -> bool {
    let Some(name) = path.to_str() else {
        return false;
    };
    name.split(std::path::MAIN_SEPARATOR).all(|part| {
        (!cfg!(windows) || crate::shared_storage::valid_windows_component(part))
            && !matches!(part, "" | "." | "..")
            && !part.contains(['\0', ':'])
            && !part.contains(['/', '\\'])
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildManifest {
    pub unit_outputs: BTreeSet<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn build_index_never_writes_through_links() {
        let root = tempfile::tempdir().unwrap();
        let storage = SharedStorage::for_test(root.path());
        let hashes = BTreeSet::new();
        storage.save_build_outputs(&hashes).unwrap();
        let manifest = BuildManifest {
            unit_outputs: hashes.clone(),
        };
        let hash = blake3::hash(&serde_json::to_vec(&manifest).unwrap());
        let timestamp = storage.layout.build_index_entry(&hash.to_hex());
        let foreign = root.path().join("foreign");
        fs::write(&foreign, b"keep").unwrap();
        fs::remove_file(&timestamp).unwrap();
        std::os::unix::fs::symlink(&foreign, &timestamp).unwrap();
        storage.save_build_outputs(&hashes).unwrap();
        assert_eq!(fs::read(&foreign).unwrap(), b"keep");
        assert!(timestamp.symlink_metadata().unwrap().is_file());

        let partition = timestamp.parent().unwrap();
        fs::remove_dir_all(partition).unwrap();
        std::os::unix::fs::symlink(root.path(), partition).unwrap();
        assert!(storage.save_build_outputs(&hashes).is_err());
        assert!(!root.path().join(timestamp.file_name().unwrap()).exists());
    }

    #[test]
    fn traversal_failure_never_publishes_partial_output() {
        let root = tempfile::tempdir().unwrap();
        let storage = SharedStorage::for_test(root.path());
        let out = root.path().join("out");
        assert!(storage.insert_or_dedup_out_dir(&out).is_err());
        fs::create_dir_all(out.join("nested")).unwrap();
        assert!(storage.insert_or_dedup_out_dir(&out).is_err());
        SharedStorage::write_test_output(out.join("a"), "first");
        SharedStorage::write_test_output(out.join("nested/b"), "second");
        let entries = walkdir::WalkDir::new(&out)
            .sort_by_file_name()
            .into_iter()
            .map(|entry| {
                let entry = entry.unwrap();
                if entry.path().ends_with("nested/b") {
                    Err(io::Error::from(ErrorKind::PermissionDenied))
                } else {
                    Ok(entry)
                }
            });
        let error = storage.insert_tree(&out, entries).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        let first = blake3::hash(b"first").to_string();
        assert!(storage.layout.object(&first).exists());
        let partial = serde_json::to_vec(&serde_json::json!({"objects":{"a":first}})).unwrap();
        assert!(
            !storage
                .layout
                .object(&blake3::hash(&partial).to_hex())
                .exists()
        );
        #[cfg(unix)]
        {
            let link = out.join("foreign");
            std::os::unix::fs::symlink(root.path(), &link).unwrap();
            assert!(storage.insert_or_dedup_out_dir(&out).is_err());
            assert!(storage.insert_or_dedup_out_dir(&link).is_err());
            fs::remove_file(link).unwrap();
        }
        let hash = storage.insert_or_dedup_out_dir(&out).unwrap();
        let bytes = fs::read(storage.layout.object(&hash)).unwrap();
        assert_eq!(hash, blake3::hash(&bytes).to_string());
        let entry: UnitOutputEntry = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            entry.objects,
            BTreeMap::from([
                (PathBuf::from("a"), first),
                (
                    PathBuf::from("nested").join("b"),
                    blake3::hash(b"second").to_string()
                ),
            ])
        );
    }

    #[test]
    fn aggregate_install_rejects_obstructed_destination() {
        let root = tempfile::tempdir().unwrap();
        let storage = SharedStorage::for_test(root.path());
        let out = root.path().join("out");
        fs::create_dir(&out).unwrap();
        SharedStorage::write_test_output(out.join("a"), "data");
        let digest = storage.insert_or_dedup_out_dir(&out).unwrap();
        let destination = storage.layout.object(&digest);
        let bytes = fs::read(&destination).unwrap();
        fs::remove_file(&destination).unwrap();

        // Stage after the initial miss and hold installation until the
        // competing writer has created its destination.
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                fs::create_dir(&destination).unwrap();
                fs::write(destination.join("foreign"), "keep").unwrap();
                barrier.wait();
            });
            let result = storage.install(blake3::hash(&bytes), |staged| {
                fs::write(staged, &bytes)?;
                barrier.wait();
                barrier.wait();
                Ok(())
            });
            assert!(result.is_err());
        });
        assert!(storage.insert_or_dedup_out_dir(&out).is_err());
        assert!(!storage.unit_output_exists(&digest));
        assert_eq!(fs::read(destination.join("foreign")).unwrap(), b"keep");
        fs::remove_dir_all(&destination).unwrap();
        assert_eq!(storage.insert_or_dedup_out_dir(&out).unwrap(), digest);
        assert!(storage.unit_output_exists(&digest));
    }

    #[test]
    fn lookup_preserves_io_errors() {
        let root = tempfile::tempdir().unwrap();
        let storage = SharedStorage::for_test(root.path());
        let digest = storage.store_bytes(b"data").unwrap();
        let error = storage
            .read_object::<()>(digest, |_| Err(ErrorKind::PermissionDenied.into()))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(error.to_string().contains("failed to verify"));
    }

    #[test]
    fn aggregate_content_and_members_are_verified() {
        let root = tempfile::tempdir().unwrap();
        let storage = SharedStorage::for_test(root.path());
        let member = storage.store_bytes(b"data").unwrap().to_string();
        let aggregate = |name: &str| {
            let bytes =
                serde_json::to_vec(&serde_json::json!({"objects":{(name):member}})).unwrap();
            storage.store_bytes(&bytes).unwrap().to_string()
        };
        let valid = aggregate("a/b");
        for name in [
            "", ".", "../x", "a/./b", "a//b", "/root", "C:/x", "a\\b", "a/",
        ] {
            assert!(!storage.unit_output_exists(&aggregate(name)), "{name}");
        }
        for invalid in ["{", r#"{"objects":{"x":"../bad"}}"#] {
            let digest = storage.store_bytes(invalid.as_bytes()).unwrap();
            assert!(!storage.unit_output_exists(&digest.to_string()));
        }
        let wrong = aggregate("other");
        let path = storage.layout.object(&wrong);
        let valid_path = storage.layout.object(&valid);
        fs::copy(&valid_path, &path).unwrap();
        assert!(!storage.unit_output_exists(&wrong));
        assert!(storage.unit_output_exists(&valid));
        #[cfg(unix)]
        {
            fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&valid_path, &path).unwrap();
            assert!(!storage.unit_output_exists(&wrong));
            let member_path = storage.layout.object(&member);
            let target = root.path().join("foreign");
            fs::rename(&member_path, &target).unwrap();
            std::os::unix::fs::symlink(&target, &member_path).unwrap();
            assert!(!storage.unit_output_exists(&valid));
            assert!(storage.store_bytes(b"data").is_err());
            assert_eq!(fs::read(target).unwrap(), b"data");
        }
    }
}
