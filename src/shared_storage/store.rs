//! A named root lists candidate manifests, newest first. Each manifest has a
//! versioned envelope and a files map for reachability. Unknown formats miss
//! on read and are never rewritten by an index update. Only explicit mutable
//! snapshots replace unconditional roots. Their caller must validate freshness
//! independently before using a snapshot.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, ensure};
use cargo_util::paths;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::health::Recorder;
use super::keys::{ContentHash, InputDigest, LookupKey, RootedPath};
use super::layout::SharedStorageLayout;
use super::{check_directory, check_partition, locking, open_regular, read_limited};
use crate::CargoResult;

pub(crate) type EntryPin = Arc<File>;
pub(super) const MAX_MANIFEST: u64 = 16 << 20;
pub(super) const MAX_INDEX: u64 = 4 << 20;
pub(crate) const MAX_CANDIDATES: usize = 64;

/// One regular file of a stored tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredFile {
    /// BLAKE3 hash of the file's contents, naming its object.
    pub(crate) hash: ContentHash,
    /// Unix permission bits.
    #[serde(default)]
    pub(crate) mode: Option<u32>,
}

/// The part of every manifest that garbage collection follows.
#[derive(Deserialize)]
pub(crate) struct ManifestFiles {
    pub(crate) files: BTreeMap<PathBuf, StoredFile>,
}

/// An object stored by [`Store::store_object`].
pub(crate) struct StoredObject {
    pub(crate) file: StoredFile,
    pub(crate) pin: EntryPin,
}

/// One file condition that must hold for a [`Candidate`] to match.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateFile {
    pub(crate) path: RootedPath,
    pub(crate) digest: InputDigest,
}

/// One environment variable condition that must hold for a [`Candidate`] to
/// match.
///
/// Stores only a BLAKE3 digest of the normalized value (never the raw value) so
/// secrets in `rerun-if-env-changed` or `env!` never leak into shared indexes
/// or remote storage tiers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateEnv {
    pub(crate) name: String,
    pub(crate) value_hash: Option<ContentHash>,
}

/// One manifest listed by a named root.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Candidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) request: Option<ContentHash>,
    /// Files whose observed digests must match for the candidate to apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) files: Vec<CandidateFile>,
    /// Environment variables whose hashed values must match for the candidate
    /// to apply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) env: Vec<CandidateEnv>,
    /// Hash of the candidate's manifest.
    pub(crate) entry: ContentHash,
}

impl Candidate {
    /// A candidate for the manifest `entry` that always applies.
    pub(crate) fn unconditional(entry: ContentHash) -> Self {
        Self {
            request: None,
            files: Vec::new(),
            env: Vec::new(),
            entry,
        }
    }

    pub(crate) fn is_unconditional(&self) -> bool {
        self.request.is_none() && self.files.is_empty() && self.env.is_empty()
    }

    fn has_same_conditions(&self, other: &Self) -> bool {
        self.request == other.request && self.files == other.files && self.env == other.env
    }
}

/// A named root: candidate manifests, newest first.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(tag = "schema", rename = "cargo.index.v1")]
pub(crate) struct Index {
    pub(crate) candidates: Vec<Candidate>,
}

impl Index {
    pub(crate) fn merge_newer_with_limit(self, newer: Index, limit: usize) -> Index {
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut conflicts = Vec::new();
        for candidate in newer.candidates.into_iter().chain(self.candidates) {
            if let Some(prior) = candidates
                .iter()
                .find(|c| c.has_same_conditions(&candidate))
            {
                if prior.entry != candidate.entry {
                    tracing::warn!("inconsistent outputs for identical shared storage inputs");
                    conflicts.push(candidate);
                }
            } else {
                candidates.push(candidate);
            }
        }
        candidates.retain(|c| !conflicts.iter().any(|bad| c.has_same_conditions(bad)));
        candidates.truncate(limit.min(MAX_CANDIDATES));
        Index { candidates }
    }
}

pub(crate) fn decode_index(bytes: &[u8]) -> CargoResult<Index> {
    ensure!(bytes.len() as u64 <= MAX_INDEX, "oversized index");
    #[derive(Deserialize)]
    #[serde(tag = "schema", deny_unknown_fields)]
    enum WireIndex {
        #[serde(rename = "cargo.index.v1")]
        Current { candidates: Vec<Candidate> },
    }
    let WireIndex::Current { candidates } = serde_json::from_slice(bytes)?;
    checked_index(candidates)
}

pub(super) fn checked_index(candidates: Vec<Candidate>) -> CargoResult<Index> {
    let index = Index { candidates };
    ensure!(
        index.candidates.len() <= MAX_CANDIDATES,
        "too many candidates"
    );
    for (i, candidate) in index.candidates.iter().enumerate() {
        ensure!(
            candidate
                .files
                .windows(2)
                .all(|pair| pair[0].path < pair[1].path)
                && candidate
                    .env
                    .windows(2)
                    .all(|pair| pair[0].name < pair[1].name),
            "unordered or duplicate conditions"
        );
        ensure!(
            !index.candidates[..i]
                .iter()
                .any(|prior| prior.has_same_conditions(candidate)),
            "ambiguous candidate conditions"
        );
    }
    Ok(index)
}

#[derive(Serialize, Deserialize)]
enum ManifestSchema {
    #[serde(rename = "cargo.manifest.v1")]
    Current,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest<T> {
    schema: ManifestSchema,
    payload: T,
}

pub(super) fn encode_manifest<T: Serialize>(payload: &T) -> CargoResult<Vec<u8>> {
    Ok(serde_json::to_vec(&Manifest {
        schema: ManifestSchema::Current,
        payload,
    })?)
}

pub(crate) fn decode_manifest<T: DeserializeOwned>(bytes: &[u8]) -> CargoResult<T> {
    ensure!(bytes.len() as u64 <= MAX_MANIFEST, "oversized manifest");
    Ok(serde_json::from_slice::<Manifest<T>>(bytes)?.payload)
}

pub(crate) enum LoadedManifest<T> {
    Missing,
    Unavailable(io::Error),
    Corrupted,
    Found(EntryPin, T),
}

#[derive(Debug)]
pub(crate) struct Store {
    pub(crate) observer: Option<super::analysis::Sink>,
    pub(crate) layout: SharedStorageLayout,
    pub(super) pin: EntryPin,
    health: Recorder,
}

impl Store {
    pub(crate) fn open(root: &Path) -> CargoResult<Self> {
        Self::open_with_health(root, &Recorder::default())
    }

    pub(crate) fn open_with_health(root: &Path, health: &Recorder) -> CargoResult<Self> {
        paths::create_dir_all(root)?;
        let layout = SharedStorageLayout::new(root);
        check_directory(&layout.root)?;
        let pin = Arc::new(locking::lock(
            &layout.gc_lock,
            crate::util::flock::lock_shared,
        )?);
        for dir in [
            &layout.objects,
            &layout.manifests,
            &layout.index,
            layout.index_locks.parent().unwrap(),
            &layout.index_locks,
            &layout.staging,
        ] {
            paths::create_dir_all(dir)?;
            check_directory(dir)?;
        }
        Ok(Self {
            layout,
            pin,
            health: health.clone(),
            observer: None,
        })
    }

    pub(crate) fn pin(&self, _hash: ContentHash) -> io::Result<EntryPin> {
        Ok(self.pin.clone())
    }

    /// Check a bounded source snapshot before handing it to the consumer.
    pub(super) fn read_object(&self, hash: ContentHash, limit: u64) -> Option<Vec<u8>> {
        let path = self.layout.object_path(hash);
        let bytes = read_limited(&path, limit)
            .inspect_err(|err| self.object_read_error(err))
            .ok()?;
        self.matches_object(hash, ContentHash::of_bytes(&bytes))
            .then_some(bytes)
    }

    fn matches_object(&self, expected: ContentHash, actual: ContentHash) -> bool {
        if actual != expected {
            self.health.record(|h| h.object_corruptions += 1);
            return false;
        }
        true
    }

    pub(crate) fn object_present(&self, hash: ContentHash) -> bool {
        let path = self.layout.object_path(hash);
        check_partition(&path)
            .and_then(|()| file_hash(&path))
            .inspect_err(|err| self.object_read_error(err))
            .is_ok_and(|actual| self.matches_object(hash, actual))
    }

    fn object_read_error(&self, err: &io::Error) {
        self.health.record(|h| match err.kind() {
            io::ErrorKind::NotFound => h.missing_objects += 1,
            _ => h.read_failures += 1,
        });
    }

    pub(crate) fn store_object(&self, src: &Path, hash: ContentHash) -> CargoResult<StoredObject> {
        self.install_object(src, hash)
            .inspect_err(|_| self.health.record(|h| h.write_failures += 1))
    }

    fn install_object(&self, src: &Path, hash: ContentHash) -> CargoResult<StoredObject> {
        let metadata = src.symlink_metadata()?;
        ensure!(metadata.is_file(), "expected regular file");
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(metadata.permissions().mode() & 0o777)
        };
        #[cfg(not(unix))]
        let mode = None;
        let dst = self.layout.object_path(hash);
        create_partition(&dst)?;
        let existing = match file_hash(&dst) {
            Ok(actual) => Some(actual),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if existing != Some(hash) {
            if existing.is_some() {
                self.health.record(|h| h.object_corruptions += 1);
            }
            let mut staged = self.stage()?;
            let mut source = open_regular(src)?.take(metadata.len().saturating_add(1));
            ensure!(
                io::copy(&mut source, &mut staged)? == metadata.len(),
                "storage source changed"
            );
            ensure!(file_hash(staged.path())? == hash, "storage source changed");
            if let Some(damaged) = existing {
                // Replace only a known bad regular file. An atomic rename
                // leaves any build hard-linked to the old inode untouched.
                if file_hash(&dst)? == damaged {
                    staged.into_temp_path().persist(&dst)?;
                    self.health.record(|h| h.object_repairs += 1);
                }
            } else {
                install(staged, &dst)?;
            }
            ensure!(file_hash(&dst)? == hash, "invalid stored object");
        }
        Ok(StoredObject {
            file: StoredFile { hash, mode },
            pin: self.pin.clone(),
        })
    }

    fn stage(&self) -> io::Result<tempfile::NamedTempFile> {
        check_directory(&self.layout.staging)?;
        tempfile::NamedTempFile::new_in(&self.layout.staging)
    }

    /// Callers supply a fresh private destination. Hash the independent copy
    /// before installation because a build may have hard links to the source.
    pub(crate) fn materialize_object(&self, file: &StoredFile, dst: &Path) -> CargoResult<u64> {
        let parent = dst.parent().unwrap();
        paths::create_dir_all(parent)?;
        let src = self.layout.object_path(file.hash);
        let source = check_partition(&src)
            .and_then(|()| open_regular(&src))
            .inspect_err(|err| self.object_read_error(err))?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        let hasher = materialize_and_hash(source, tmp.as_file_mut())
            .inspect_err(|_| self.health.record(|h| h.read_failures += 1))?;
        ensure!(
            self.matches_object(file.hash, ContentHash::from_blake3(hasher.finalize())),
            "invalid stored object"
        );
        let tmp = tmp.into_temp_path();
        #[cfg(unix)]
        if let Some(mode) = file.mode {
            use std::os::unix::fs::PermissionsExt;
            ensure!(mode <= 0o777, "invalid stored mode");
            fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
            #[cfg(target_os = "linux")]
            if mode & 0o111 != 0 {
                check_executable(&tmp)?;
            }
        }
        tmp.persist_noclobber(dst)?;
        Ok(hasher.count())
    }

    pub(crate) fn write_manifest<T: Serialize>(
        &self,
        manifest: &T,
    ) -> CargoResult<(ContentHash, EntryPin)> {
        self.install_manifest(manifest)
            .inspect_err(|_| self.health.record(|h| h.write_failures += 1))
    }

    fn install_manifest<T: Serialize>(&self, manifest: &T) -> CargoResult<(ContentHash, EntryPin)> {
        let bytes = encode_manifest(manifest)?;
        let _: ManifestFiles = decode_manifest(&bytes)?;
        let hash = ContentHash::of_bytes(&bytes);
        let path = self.layout.manifest_path(hash);
        create_partition(&path)?;
        // A torn manifest must not poison a key permanently. Only a successful
        // read of a different regular file justifies replacing it. In particular,
        // leave links and I/O errors alone. Compare at most one extra byte.
        let matches = || -> io::Result<bool> {
            let mut existing = Vec::with_capacity(bytes.len() + 1);
            open_regular(&path)?
                .take(bytes.len() as u64 + 1)
                .read_to_end(&mut existing)?;
            Ok(existing == bytes)
        };
        enum Installation {
            New,
            Repair,
        }
        let installation = match matches() {
            Ok(true) => return Ok((hash, self.pin.clone())),
            Ok(false) => {
                self.health.record(|h| h.manifest_corruptions += 1);
                Installation::Repair
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Installation::New,
            Err(e) => return Err(e.into()),
        };
        let mut staged = self.stage()?;
        staged.write_all(&bytes)?;
        match installation {
            Installation::New => install(staged, &path)?,
            Installation::Repair if !matches()? => {
                staged.into_temp_path().persist(&path)?;
                self.health.record(|h| h.manifest_repairs += 1);
            }
            Installation::Repair => {}
        }
        ensure!(
            read_limited(&path, MAX_MANIFEST)? == bytes,
            "stored manifest changed"
        );
        Ok((hash, self.pin.clone()))
    }

    pub(crate) fn load_manifest<T: DeserializeOwned>(
        &self,
        hash: ContentHash,
    ) -> LoadedManifest<T> {
        match read_limited(&self.layout.manifest_path(hash), MAX_MANIFEST) {
            Ok(bytes) if ContentHash::of_bytes(&bytes) == hash => match decode_manifest(&bytes) {
                Ok(manifest) => LoadedManifest::Found(self.pin.clone(), manifest),
                Err(_) => {
                    self.health.record(|h| h.read_failures += 1);
                    LoadedManifest::Corrupted
                }
            },
            Ok(_) => {
                self.health.record(|h| h.manifest_corruptions += 1);
                LoadedManifest::Corrupted
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.health.record(|h| h.missing_manifests += 1);
                LoadedManifest::Missing
            }
            Err(e) => {
                self.health.record(|h| h.read_failures += 1);
                match e.kind() {
                    io::ErrorKind::InvalidData => LoadedManifest::Corrupted,
                    _ => LoadedManifest::Unavailable(e),
                }
            }
        }
    }

    pub(super) fn current_index(&self, key: LookupKey) -> CargoResult<Index> {
        match read_limited(&self.layout.index_entry(key), MAX_INDEX) {
            Ok(bytes) => {
                decode_index(&bytes).inspect_err(|_| self.health.record(|h| h.invalid_indexes += 1))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Index::default()),
            Err(e) => {
                self.health.record(|h| h.read_failures += 1);
                Err(e.into())
            }
        }
    }

    pub(crate) fn read_index(&self, key: LookupKey) -> Index {
        self.current_index(key).unwrap_or_default()
    }

    pub(super) fn lock_index(&self, key: LookupKey) -> CargoResult<File> {
        let path = self.layout.index_lock(key);
        check_directory(self.layout.index_locks.parent().unwrap())?;
        create_partition(&path)?;
        Ok(locking::lock(&path, crate::util::flock::lock_exclusive)?)
    }

    pub(super) fn edit_index(
        &self,
        key: LookupKey,
        edit: impl FnOnce(Index) -> Index,
    ) -> CargoResult<()> {
        self.write_index(key, edit)
            .inspect_err(|_| self.health.record(|h| h.write_failures += 1))
    }

    fn write_index(&self, key: LookupKey, edit: impl FnOnce(Index) -> Index) -> CargoResult<()> {
        let _lock = self.lock_index(key)?;
        let index = edit(self.current_index(key)?);
        let bytes = serde_json::to_vec(&index)?;
        decode_index(&bytes)?;
        let path = self.layout.index_entry(key);
        create_partition(&path)?;
        let mut staged = self.stage()?;
        staged.write_all(&bytes)?;
        staged.persist(&path)?;
        Ok(())
    }

    pub(crate) fn update_index_with_limit(
        &self,
        key: LookupKey,
        candidate: Candidate,
        max_candidates: usize,
    ) -> CargoResult<()> {
        let LoadedManifest::Found(_, manifest) =
            self.load_manifest::<ManifestFiles>(candidate.entry)
        else {
            bail!("missing or invalid shared manifest")
        };
        for file in manifest.files.values() {
            ensure!(
                self.object_present(file.hash),
                "missing or invalid shared object"
            );
        }
        self.edit_index(key, |current| {
            current.merge_newer_with_limit(
                Index {
                    candidates: vec![candidate],
                },
                max_candidates,
            )
        })
    }

    pub(crate) fn update_index(&self, key: LookupKey, candidate: Candidate) -> CargoResult<()> {
        self.update_index_with_limit(key, candidate, MAX_CANDIDATES)
    }

    pub(crate) fn prune_candidates(&self, key: LookupKey, dead: &[Candidate]) {
        if !dead.is_empty() {
            let _ = self.edit_index(key, |mut current| {
                current.candidates.retain(|c| !dead.contains(c));
                current
            });
        }
    }

    pub(crate) fn touch_index(&self, key: LookupKey) {
        let path = self.layout.index_entry(key);
        if let Ok(file) = check_partition(&path).and_then(|()| open_regular(&path)) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
}

fn create_partition(path: &Path) -> io::Result<()> {
    let partition = path.parent().unwrap();
    check_directory(partition.parent().unwrap())?;
    match fs::create_dir(partition) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => check_directory(partition),
        Err(e) => Err(e),
    }
}

/// The caller must verify the destination before using it, including when
/// another writer installed its own version while we were staging.
fn install(staged: tempfile::NamedTempFile, path: &Path) -> io::Result<()> {
    let temp = staged.into_temp_path();
    match temp.persist_noclobber(path) {
        Ok(()) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error),
    }
}

/// Keep both descriptors open throughout. A clone is an independent
/// snapshot, so verify the destination even if the source still looks valid.
fn materialize_and_hash(source: File, destination: &mut File) -> io::Result<blake3::Hasher> {
    let mut buffer = [0; 64 * 1024];
    #[cfg(target_os = "linux")]
    {
        use std::io::Seek;

        let len = source.metadata()?.len();
        if len >= 128 * 1024 {
            let result = clone_contents(&source, destination, len);
            destination.rewind()?;
            match result {
                Ok(()) => {
                    tracing::trace!("verifying cloned storage object");
                    return copy_and_hash(destination, io::sink(), &mut buffer);
                }
                Err(error) => tracing::trace!(%error, "cannot clone storage object"),
            }
            // A failed clone can have copied a prefix. Start the streaming
            // fallback at the beginning of the source and with an empty file
            // even on partially supported mounts.
            (&source).rewind()?;
            destination.set_len(0)?;
        }
    }
    copy_and_hash(source, destination, &mut buffer)
}

/// Let the file system share the blocks of both files.
#[cfg(target_os = "linux")]
fn clone_contents(source: &File, destination: &File, len: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: FICLONE takes the source descriptor by value. Both
    // descriptors stay live and the destination is a fresh private file.
    let result = unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // The datasets of a ZFS pool are separate file systems for FICLONE, but
    // copy_file_range can still share their blocks.
    if error.raw_os_error() == Some(libc::EXDEV) {
        return copy_range(source, destination, len);
    }
    Err(error)
}

/// Copy the first `len` bytes in the kernel. This fails with `EXDEV` for two
/// file systems of different types.
#[cfg(target_os = "linux")]
fn copy_range(source: &File, destination: &File, len: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let mut remaining = len;
    while remaining > 0 {
        let count = usize::try_from(remaining).unwrap_or(usize::MAX);
        // SAFETY: Both descriptors stay live. Null offsets select and advance
        // the positions of the files.
        let copied = unsafe {
            libc::copy_file_range(
                source.as_raw_fd(),
                std::ptr::null_mut(),
                destination.as_raw_fd(),
                std::ptr::null_mut(),
                count,
                0,
            )
        };
        match u64::try_from(copied) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(copied) => remaining -= copied,
            Err(_) => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

/// Hash the bytes written to a private file in the same pass that copies
/// them. Never reopen the source between verification and materialization.
pub(super) fn copy_and_hash(
    mut source: impl io::Read,
    mut output: impl io::Write,
    buffer: &mut [u8],
) -> io::Result<blake3::Hasher> {
    assert!(!buffer.is_empty());
    let mut hasher = blake3::Hasher::new();
    loop {
        let n = match source.read(buffer) {
            Ok(0) => return Ok(hasher),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        output.write_all(&buffer[..n])?;
        hasher.update(&buffer[..n]);
    }
}

pub(super) fn file_hash(path: &Path) -> io::Result<ContentHash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(open_regular(path)?)?;
    Ok(hasher.finalize().into())
}

#[cfg(target_os = "linux")]
fn check_executable(path: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let file = File::open(path)?;
    // Concurrent forks can briefly retain our old write descriptor until
    // exec closes it. Retry only contention and never install an executable
    // without obtaining the lease. Bound the backoff to 32 ms in total.
    let mut delay = 125;
    loop {
        // SAFETY: the read descriptor remains live for the entire call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) } != -1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::WouldBlock || delay > 16_000 {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_micros(delay));
        delay *= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn executable_waits_for_a_transient_inherited_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("executable");
        let writer = File::create(&path).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(2));
                drop(writer);
            });
            check_executable(&path).unwrap();
        });
        let _busy = File::options().write(true).open(&path).unwrap();
        assert_eq!(
            check_executable(&path).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_range_requires_the_expected_length() {
        let dir = tempfile::tempdir().unwrap();
        let bytes: Vec<_> = (0..300_000).map(|n: u32| n as u8).collect();
        fs::write(dir.path().join("source"), &bytes).unwrap();
        let copy = |len| {
            let source = File::open(dir.path().join("source")).unwrap();
            let destination = File::create(dir.path().join("destination")).unwrap();
            copy_range(&source, &destination, len)
        };
        copy(bytes.len() as u64).unwrap();
        assert_eq!(fs::read(dir.path().join("destination")).unwrap(), bytes);
        assert_eq!(
            copy(bytes.len() as u64 + 1).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    /// The streaming fallback reads from the start after a partial clone.
    #[test]
    fn materialized_file_has_the_digest_of_its_source() {
        let dir = tempfile::tempdir().unwrap();
        for len in [0, 100, 128 * 1024, 300_000] {
            let bytes = vec![7; len];
            let path = dir.path().join("source");
            fs::write(&path, &bytes).unwrap();
            let mut destination = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            let hash = materialize_and_hash(File::open(&path).unwrap(), destination.as_file_mut())
                .unwrap();
            assert_eq!(hash.finalize(), blake3::hash(&bytes));
            assert_eq!(fs::read(destination.path()).unwrap(), bytes);
        }
    }

    fn candidate(condition: u8, output: u8) -> Candidate {
        Candidate {
            request: Some(ContentHash::of_bytes(&[condition])),
            ..Candidate::unconditional(ContentHash::of_bytes(&[output]))
        }
    }

    #[test]
    fn health_separates_missing_damaged_and_unreadable_records() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let recorder = Recorder::default();
        let hash = ContentHash::of_bytes(b"stored");
        let disabled = Store::open_with_health(dir.path(), &recorder)?;
        recorder.enable();
        let store = Store::open_with_health(dir.path(), &recorder)?;
        assert!(!disabled.object_present(hash));
        assert!(!store.object_present(hash));
        assert!(matches!(
            store.load_manifest::<ManifestFiles>(hash),
            LoadedManifest::Missing
        ));
        let key = LookupKey::from_hash(hash);
        assert!(store.read_index(key).candidates.is_empty());
        let index = store.layout.index_entry(key);
        create_partition(&index)?;
        fs::write(index, b"unsupported")?;
        assert!(store.read_index(key).candidates.is_empty());

        let src = dir.path().join("input");
        fs::write(&src, b"stored")?;
        let object = store.store_object(&src, hash)?;
        assert_eq!(store.read_object(hash, 6).unwrap(), b"stored");
        fs::write(store.layout.object_path(hash), b"bad")?;
        assert!(store.read_object(hash, 6).is_none());
        assert!(
            store
                .materialize_object(&object.file, &dir.path().join("copy"))
                .is_err()
        );
        store.store_object(&src, hash)?;
        assert!(store.object_present(hash));
        assert!(
            store
                .store_object(&src, ContentHash::of_bytes(b"other"))
                .is_err()
        );

        let manifest = serde_json::json!({"files":{}});
        let (id, _pin) = store.write_manifest(&manifest)?;
        // Correct digest but incompatible payload type.
        assert!(matches!(
            store.load_manifest::<u64>(id),
            LoadedManifest::Corrupted
        ));
        fs::write(store.layout.manifest_path(id), b"bad")?;
        assert!(matches!(
            store.load_manifest::<ManifestFiles>(id),
            LoadedManifest::Corrupted
        ));
        store.write_manifest(&manifest)?;

        let counts = recorder.take();
        assert_eq!(counts.missing_objects, 1);
        assert_eq!(counts.missing_manifests, 1);
        assert_eq!(counts.invalid_indexes, 1);
        assert_eq!(counts.object_corruptions, 3);
        assert_eq!(counts.object_repairs, 1);
        assert_eq!(counts.manifest_corruptions, 2);
        assert_eq!(counts.manifest_repairs, 1);
        assert_eq!(counts.write_failures, 1);
        assert_eq!(counts.read_failures, 1);
        assert_eq!(recorder.take().object_corruptions, 0);
        Ok(())
    }

    #[test]
    fn materialization_respects_destination_filesystem_aliases() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("store"))?;
        let src = dir.path().join("source");
        fs::write(&src, b"stored")?;
        let object = store.store_object(&src, ContentHash::of_bytes(b"stored"))?;
        // Probe the actual volume. Case sensitivity and Unicode normalization
        // can differ between two volumes mounted on the same host.
        for (existing, requested) in [
            ("File", "file"),
            ("caf\u{e9}", "cafe\u{301}"),
            ("identical", "identical"),
        ] {
            let original = dir.path().join(existing);
            let target = dir.path().join(requested);
            fs::write(&original, b"keep")?;
            let alias = target.try_exists()?;
            let result = store.materialize_object(&object.file, &target);
            if alias {
                assert!(result.is_err());
            } else {
                result?;
                assert_eq!(fs::read(target)?, b"stored");
            }
            assert_eq!(fs::read(original)?, b"keep");
        }
        Ok(())
    }

    #[test]
    fn materialization_verifies_an_independent_copy() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store")).unwrap();
        let src = dir.path().join("source");
        let dst = dir.path().join("output");
        let bytes = vec![9; 128 * 1024 + 1];
        fs::write(&src, &bytes).unwrap();
        let hash = ContentHash::of_bytes(&bytes);
        let object = store.store_object(&src, hash).unwrap();
        store.materialize_object(&object.file, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), bytes);
        fs::write(&dst, "edited").unwrap();
        assert_eq!(fs::read(store.layout.object_path(hash)).unwrap(), bytes);
        fs::write(&dst, &bytes).unwrap();
        fs::write(store.layout.object_path(hash), vec![2; bytes.len()]).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), bytes);
        let other = dir.path().join("other");
        assert!(store.materialize_object(&object.file, &other).is_err());
        assert!(!other.exists());
    }

    #[test]
    fn republishing_repairs_a_torn_manifest_without_modifying_its_readers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let manifest = serde_json::json!({"files":{}});
        let (hash, _pin) = store.write_manifest(&manifest).unwrap();
        let path = store.layout.manifest_path(hash);
        let bytes = fs::read(&path).unwrap();
        for damaged in [
            bytes[..bytes.len() / 2].to_vec(),
            [bytes.as_slice(), b"x"].concat(),
        ] {
            fs::write(&path, &damaged).unwrap();
            let reader = dir.path().join("reader");
            fs::hard_link(&path, &reader).unwrap();
            assert_eq!(store.write_manifest(&manifest).unwrap().0, hash);
            assert_eq!(fs::read(&reader).unwrap(), damaged);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            fs::remove_file(reader).unwrap();
        }
    }

    #[test]
    fn index_schema_and_merge() {
        let bytes = serde_json::to_vec(&Index::default()).unwrap();
        assert_eq!(bytes, br#"{"schema":"cargo.index.v1","candidates":[]}"#);
        assert!(decode_index(br#"{"schema":"unknown","candidates":[]}"#).is_err());
        let older = Index {
            candidates: vec![candidate(1, 1), candidate(2, 2), candidate(3, 3)],
        };
        let newer = Index {
            candidates: vec![candidate(1, 1), candidate(4, 1), candidate(2, 0)],
        };
        let merged = older.merge_newer_with_limit(newer, 2);
        assert_eq!(merged.candidates, [candidate(1, 1), candidate(4, 1)]);
    }

    #[test]
    fn racing_writers_retain_distinct_conditions_for_one_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let (entry, _pin) = store
            .write_manifest(&serde_json::json!({"files":{}}))
            .unwrap();
        let key = LookupKey::from_hash(entry);
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for i in [1, 2, 1] {
                let barrier = &barrier;
                let store = &store;
                scope.spawn(move || {
                    barrier.wait();
                    store
                        .update_index(
                            key,
                            Candidate {
                                entry,
                                ..candidate(i, 0)
                            },
                        )
                        .unwrap();
                });
            }
        });
        assert_eq!(store.read_index(key).candidates.len(), 2);
        store.prune_candidates(
            key,
            &[Candidate {
                entry,
                ..candidate(1, 0)
            }],
        );
        assert_eq!(
            store.read_index(key).candidates,
            [Candidate {
                entry,
                ..candidate(2, 0)
            }]
        );
    }
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn publication_leaves_obstructions_alone() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("store")).unwrap();
        let foreign = root.path().join("foreign");
        fs::write(&foreign, b"keep").unwrap();
        let manifest = serde_json::json!({"files":{}});
        let digest = ContentHash::of_bytes(&encode_manifest(&manifest).unwrap());
        let path = store.layout.manifest_path(digest);
        create_partition(&path).unwrap();
        symlink(&foreign, &path).unwrap();
        assert!(store.write_manifest(&manifest).is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"keep");

        let digest = ContentHash::of_bytes(b"keep");
        let path = store.layout.object_path(digest);
        let partition = path.parent().unwrap();
        symlink(root.path(), partition).unwrap();
        assert!(store.store_object(&foreign, digest).is_err());
        assert!(!root.path().join(path.file_name().unwrap()).exists());
        fs::remove_file(partition).unwrap();
        fs::create_dir(partition).unwrap();
        let consumer = root.path().join("consumer");
        fs::write(&consumer, b"damaged").unwrap();
        fs::hard_link(&consumer, &path).unwrap();
        store.store_object(&foreign, digest).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"keep");
        assert_eq!(fs::read(consumer).unwrap(), b"damaged");
    }
}
