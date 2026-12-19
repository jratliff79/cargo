//! On-disk layout of a shared storage version directory.

use std::path::{Path, PathBuf};

use super::keys::{ContentHash, LookupKey};

#[derive(Clone, Debug)]
pub struct SharedStorageLayout {
    /// Root directory of this shared-storage version (e.g. `$CARGO_HOME/storage/v2`).
    pub root: PathBuf,
    /// Content addressed files partitioned by `hash[..2]/hash[2..]`.
    pub objects: PathBuf,
    /// Content addressed manifests of stored trees, partitioned by
    /// `hash[..2]/hash[2..]`.
    pub manifests: PathBuf,
    /// Named roots listing candidate manifests, partitioned by
    /// `key[..2]/key[2..].json`. A root's modification time records when it was
    /// last used.
    pub index: PathBuf,
    /// Per-root lock files serializing updates to `index/`, partitioned by
    /// `key[..2]/key[2..].lock` and reclaimed by GC when stale.
    pub index_locks: PathBuf,
    /// Advisory locks for concurrent cache misses, partitioned by input hash.
    pub leases: PathBuf,
    /// Last used timestamps of build manifests, named by the manifest's object hash.
    /// These are the roots for garbage collecting `objects`.
    pub build_index: PathBuf,
    /// Staging area for files being inserted into `objects`.
    pub staging: PathBuf,
    pub gc_lock: PathBuf,
}

impl SharedStorageLayout {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            objects: root.join("objects"),
            manifests: root.join("manifests"),
            index: root.join("index"),
            index_locks: root.join(".locks/index"),
            leases: root.join(".locks/leases"),
            build_index: root.join("build-index"),
            staging: root.join(".staging"),
            gc_lock: root.join(".gc.lock"),
        }
    }

    /// Returns the path of the object with the given validated hash.
    pub(crate) fn object_path(&self, hash: ContentHash) -> PathBuf {
        hash.partitioned_path(&self.objects)
    }

    /// Returns the path of the object with the given hex encoded hash.
    pub fn object(&self, hash: &str) -> PathBuf {
        self.object_path(ContentHash::from_hex(hash).expect("validated object hash"))
    }

    /// Returns the path of the manifest with the given validated hash.
    pub(crate) fn manifest_path(&self, hash: ContentHash) -> PathBuf {
        hash.partitioned_path(&self.manifests)
    }

    /// Returns the path of the named root `key`.
    pub(crate) fn index_entry(&self, key: LookupKey) -> PathBuf {
        key.as_hash()
            .partitioned_path_with_ext(&self.index, ".json")
    }

    /// Returns the path of the lock serializing updates to the named root `key`.
    pub(crate) fn index_lock(&self, key: LookupKey) -> PathBuf {
        key.as_hash()
            .partitioned_path_with_ext(&self.index_locks, ".lock")
    }

    /// Returns the path of the last-used timestamp for the build manifest with the given hash.
    pub fn build_index_entry(&self, hash: &str) -> PathBuf {
        self.build_index.join(&hash[..2]).join(&hash[2..])
    }
}
