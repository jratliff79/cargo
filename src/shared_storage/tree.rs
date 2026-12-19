//! Private tree snapshots. Encode raw paths as hex strings to preserve Unix
//! names that JSON cannot represent, including non-UTF-8 directory names.
//! Only canonical relative names and links to regular members are supported.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, ensure};
use cargo_util::paths;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use super::keys::{ContentHash, LookupKey};
use super::store::{Candidate, EntryPin, Index, LoadedManifest, Store, StoredFile, file_hash};
use crate::CargoResult;

const MAX_ENTRIES: usize = 65536;
const MAX_BYTES: u64 = 4 << 30;

#[derive(Default, Serialize, Deserialize)]
enum TreeSchema {
    #[default]
    #[serde(rename = "cargo.tree.v1")]
    Current,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tree {
    schema: TreeSchema,
    files: BTreeMap<String, StoredFile>,
    links: BTreeMap<String, String>,
    empty_dirs: BTreeSet<String>,
}

pub(crate) struct StoredTree {
    tree: Tree,
    _pin: EntryPin,
}

fn encode(path: &Path) -> CargoResult<String> {
    Ok(hex::encode(paths::path2bytes(path)?))
}

fn decode(name: &str) -> CargoResult<PathBuf> {
    ensure!(
        !name.is_empty() && name.len() <= 8192,
        "invalid tree path length"
    );
    let bytes = hex::decode(name)?;
    ensure!(!bytes.contains(&0), "invalid tree name");
    let path = paths::bytes2path(&bytes)?;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            bail!("invalid tree path")
        };
        #[cfg(windows)]
        ensure!(
            !part.to_string_lossy().contains(':') && !part.to_string_lossy().ends_with([' ', '.']),
            "invalid Windows path"
        );
        normalized.push(part);
    }
    ensure!(encode(&normalized)? == name, "noncanonical tree path");
    Ok(path)
}

impl Tree {
    fn check(&self) -> CargoResult<()> {
        ensure!(
            self.files.len() + self.links.len() + self.empty_dirs.len() <= MAX_ENTRIES,
            "too many tree members"
        );
        let mut names = BTreeSet::new();
        for name in self
            .files
            .keys()
            .chain(self.links.keys())
            .chain(&self.empty_dirs)
        {
            let path = decode(name)?;
            ensure!(names.insert(path), "duplicate tree member");
        }
        for name in &names {
            ensure!(
                !name
                    .ancestors()
                    .skip(1)
                    .any(|parent| names.contains(parent)),
                "tree member used as directory"
            );
        }
        for (name, target) in &self.links {
            ensure!(cfg!(unix), "links unsupported on this platform");
            let target = decode(name)?.parent().unwrap().join(decode(target)?);
            ensure!(
                self.files.contains_key(&encode(&target)?),
                "invalid tree link target"
            );
        }
        Ok(())
    }
}

impl Store {
    pub(crate) fn store_tree(&self, dir: &Path) -> CargoResult<StoredTree> {
        ensure!(dir.symlink_metadata()?.is_dir(), "expected directory");
        let mut tree = Tree::default();
        let mut budget = MAX_BYTES;
        for (i, entry) in WalkDir::new(dir)
            .min_depth(1)
            .max_open(2)
            .into_iter()
            .enumerate()
        {
            ensure!(i < MAX_ENTRIES, "too many tree members");
            let entry = entry?;
            let path = entry.path();
            let name = encode(path.strip_prefix(dir)?)?;
            if entry.file_type().is_dir() {
                if fs::read_dir(path)?.next().transpose()?.is_none() {
                    tree.empty_dirs.insert(name);
                }
            } else if entry.file_type().is_symlink() {
                tree.links.insert(name, encode(&fs::read_link(path)?)?);
            } else {
                ensure!(entry.file_type().is_file(), "unsupported tree member");
                budget = budget
                    .checked_sub(entry.metadata()?.len())
                    .ok_or_else(|| anyhow::format_err!("tree too large"))?;
                tree.files
                    .insert(name, self.store_object(path, file_hash(path)?)?.file);
            }
        }
        tree.check()?;
        Ok(StoredTree {
            tree,
            _pin: self.pin.clone(),
        })
    }

    pub(crate) fn publish_tree(&self, key: LookupKey, stored: StoredTree) -> CargoResult<()> {
        for file in stored.tree.files.values() {
            ensure!(self.object_present(file.hash), "tree member unavailable");
        }
        let (hash, _pin) = self.write_manifest(&stored.tree)?;
        self.edit_index(key, |_| Index {
            candidates: vec![Candidate::unconditional(hash)],
        })
    }

    pub(crate) fn restore_tree(&self, key: LookupKey, dst: &Path) -> CargoResult<bool> {
        let Some(candidate) = self
            .current_index(key)?
            .candidates
            .into_iter()
            .find(Candidate::is_unconditional)
        else {
            return Ok(false);
        };
        let hash = candidate.entry;
        let tree = match self.load_manifest::<Tree>(hash) {
            LoadedManifest::Found(_, tree) => tree,
            LoadedManifest::Unavailable(error) => return Err(error.into()),
            LoadedManifest::Missing | LoadedManifest::Corrupted => return Ok(false),
        };
        tree.check()?;
        let bytes = super::store::encode_manifest(&tree)?;
        ensure!(ContentHash::of_bytes(&bytes) == hash, "noncanonical tree");
        let mut budget = MAX_BYTES;
        for file in tree.files.values() {
            let path = self.layout.object_path(file.hash);
            match super::check_partition(&path).and_then(|()| path.symlink_metadata()) {
                Ok(metadata) if metadata.is_file() => {
                    budget = budget
                        .checked_sub(metadata.len())
                        .ok_or_else(|| anyhow::format_err!("tree too large"))?;
                }
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        ensure!(
            dst.symlink_metadata()
                .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound),
            "tree destination exists"
        );
        let stage = tempfile::tempdir_in(dst.parent().unwrap())?;
        for (name, file) in &tree.files {
            self.materialize_object(file, &stage.path().join(decode(name)?))?;
        }
        for name in &tree.empty_dirs {
            let path = stage.path().join(decode(name)?);
            paths::create_dir_all(path.parent().unwrap())?;
            fs::create_dir(path)?;
        }
        #[cfg(unix)]
        for (name, target) in &tree.links {
            let path = stage.path().join(decode(name)?);
            paths::create_dir_all(path.parent().unwrap())?;
            std::os::unix::fs::symlink(decode(target)?, path)?;
        }
        self.install_tree(key, &candidate, stage, dst)
    }

    fn install_tree(
        &self,
        key: LookupKey,
        candidate: &Candidate,
        stage: tempfile::TempDir,
        dst: &Path,
    ) -> CargoResult<bool> {
        // Serialize only the final check and installation with pruning and
        // snapshot replacement. Stage and verify all bytes before locking.
        let _lock = self.lock_index(key)?;
        if !self.current_index(key)?.candidates.contains(candidate) {
            return Ok(false);
        }
        // Keep the directory guard for cleanup if the no-replace operation
        // fails. A platform without atomic no-replace directory renames must
        // leave the destination untouched.
        let path = tempfile::TempPath::try_from_path(stage.path())?;
        path.persist_noclobber(dst)?;
        let _ = stage.keep();
        self.touch_index(key);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installation_rechecks_pruning_and_destination() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("store")).unwrap();
        let dst = root.path().join("dst");
        let src = root.path().join("src");
        fs::create_dir(&src).unwrap();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"tree"));
        store
            .publish_tree(key, store.store_tree(&src).unwrap())
            .unwrap();
        let candidate = store.current_index(key).unwrap().candidates.remove(0);
        let stage = tempfile::tempdir_in(root.path()).unwrap();
        fs::write(stage.path().join("file"), "data").unwrap();
        fs::create_dir(&dst).unwrap();
        assert!(store.install_tree(key, &candidate, stage, &dst).is_err());
        assert!(dst.read_dir().unwrap().next().is_none());
        fs::remove_dir(&dst).unwrap();

        let stage = tempfile::tempdir_in(root.path()).unwrap();
        store.prune_candidates(key, std::slice::from_ref(&candidate));
        assert!(!store.install_tree(key, &candidate, stage, &dst).unwrap());
        assert!(!dst.exists());
    }

    #[test]
    fn tree_round_trip_and_collection() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        let store = Store::open(&root.path().join("store")).unwrap();
        fs::create_dir_all(src.join("sub/empty")).unwrap();
        fs::write(src.join("a"), b"contents").unwrap();
        fs::write(src.join("sub/b"), b"contents").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(src.join("a"), fs::Permissions::from_mode(0o750)).unwrap();
            let raw = paths::bytes2path(b"\xff").unwrap();
            assert_eq!(decode(&encode(&raw).unwrap()).unwrap(), raw);
            fs::write(src.join("a\t b"), b"raw").unwrap();
            std::os::unix::fs::symlink("sub/b", src.join("link")).unwrap();
        }
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"tree"));
        store
            .publish_tree(key, store.store_tree(&src).unwrap())
            .unwrap();
        assert!(store.restore_tree(key, &dst).unwrap());
        assert_eq!(fs::read(dst.join("sub/b")).unwrap(), b"contents");
        assert!(dst.join("sub/empty").is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                dst.join("a").metadata().unwrap().permissions().mode() & 0o777,
                0o750
            );
            assert_eq!(fs::read(dst.join("a\t b")).unwrap(), b"raw");
            assert_eq!(fs::read_link(dst.join("link")).unwrap(), Path::new("sub/b"));
        }
        let layout = store.layout.clone();
        drop(store);
        let remove = super::super::garbage(&layout, None, None).unwrap();
        assert_eq!(remove, [layout.index_lock(key)]);
        let hash = ContentHash::of_bytes(b"contents");
        assert!(
            super::super::garbage(&layout, None, Some(0))
                .unwrap()
                .contains(&layout.object_path(hash))
        );
    }

    #[test]
    fn invalid_paths_and_partial_trees_do_not_escape_staging() {
        for name in ["/absolute", "../escape", "a/./b", "a//b", "a/", ""] {
            assert!(decode(&hex::encode(name)).is_err());
        }
        let mut tree = Tree::default();
        tree.empty_dirs.insert(hex::encode("a"));
        tree.links
            .insert(hex::encode("a/link"), hex::encode("../escape"));
        assert!(tree.check().is_err());
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let store = Store::open(&dir.path().join("store")).unwrap();
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a"), b"first").unwrap();
        fs::write(src.join("z"), b"last").unwrap();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"tree"));
        store
            .publish_tree(key, store.store_tree(&src).unwrap())
            .unwrap();
        let last = store.layout.object_path(ContentHash::of_bytes(b"last"));
        fs::write(last, b"bad").unwrap();
        let dst = dir.path().join("dst");
        assert!(store.restore_tree(key, &dst).is_err());
        assert!(!dst.exists());
    }
}
