//! Local content-addressed storage.
//!
//! Every open store holds one shared lock, from before lookup or staging until
//! after publication. Thus a tree of any size costs one descriptor. A manual
//! collection skips an active store. Exclusive access spans both the liveness
//! scan and deletion, so a successful publication cannot race a stale sweep.
//! Older collectors ignore this version directory. Keep the old data separate
//! since those collectors do not honor the lock.

pub(crate) mod keys;
pub(crate) mod layout;
pub(crate) mod locking;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use walkdir::WalkDir;

use self::keys::ContentHash;
use self::layout::SharedStorageLayout;
use crate::CargoResult;

use crate::ops::CleanContext;
use crate::workspace::gc::GcOpts;

/// Collect shared storage without holding the package cache lock.
pub fn collect(root: &Path, opts: &GcOpts, clean: &mut CleanContext<'_>) -> CargoResult<()> {
    if !root.try_exists()? {
        return Ok(());
    }
    check_directory(root)?;
    let layout = SharedStorageLayout::new(root);
    let Some(_exclusive) = locking::try_lock_exclusive(&layout.gc_lock)? else {
        tracing::debug!("shared storage in use, skipping collection");
        return Ok(());
    };
    // Refuse to collect if another version has created named roots whose
    // reachability this collector cannot determine.
    if layout.root.join("index").try_exists()? {
        return Ok(());
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let cutoff = opts
        .max_shared_storage_age
        .map(|age| now.saturating_sub(age.as_millis()));
    clean.remove_paths(&garbage(&layout, cutoff, opts.max_shared_storage_size)?)
}

struct Root {
    used: u128,
    path: PathBuf,
    hash: ContentHash,
}

/// Retain complete roots in descending last-use order. Charge each object
/// once, even when many units and builds share it.
fn garbage(
    layout: &SharedStorageLayout,
    cutoff: Option<u128>,
    limit: Option<u64>,
) -> CargoResult<Vec<PathBuf>> {
    let mut roots = Vec::new();
    let mut remove = Vec::new();
    if layout.staging.try_exists()? && layout.staging.symlink_metadata()?.is_dir() {
        for entry in fs::read_dir(&layout.staging)? {
            remove.push(entry?.path());
        }
    }
    for (hash, path) in entries(&layout.build_index)? {
        let used = std::str::from_utf8(&read_limited(&path, 40)?)?.parse()?;
        roots.push(Root { used, path, hash });
    }
    roots.sort_unstable_by(|a, b| b.used.cmp(&a.used).then_with(|| a.path.cmp(&b.path)));
    let objects = entries(&layout.objects)?;
    let mut live = BTreeSet::new();
    let mut remaining = limit.unwrap_or(u64::MAX);
    for root in roots {
        if cutoff.is_some_and(|cutoff| root.used < cutoff) || remaining == 0 {
            remove.push(root.path);
            continue;
        }
        let closure = build_objects(layout, root.hash)?;
        let mut budget = remaining;
        let mut fits = true;
        if limit.is_some() {
            for hash in closure.difference(&live) {
                if let Some(path) = objects.get(hash) {
                    let size = fs::symlink_metadata(path)?.len();
                    let Some(rest) = budget.checked_sub(size) else {
                        fits = false;
                        break;
                    };
                    budget = rest;
                }
            }
        }
        if fits {
            live.extend(closure);
            remaining = budget;
        } else {
            remove.push(root.path);
        }
    }
    for (hash, path) in objects {
        if !live.contains(&hash) {
            remove.push(path);
        }
    }
    Ok(remove)
}

// Only decode edges needed for collection. Build output paths are opaque.
#[derive(serde::Deserialize)]
struct BuildManifest {
    unit_outputs: BTreeSet<ContentHash>,
}

#[derive(serde::Deserialize)]
struct UnitOutputEntry {
    objects: BTreeMap<String, ContentHash>,
}

fn build_objects(
    layout: &SharedStorageLayout,
    hash: ContentHash,
) -> CargoResult<BTreeSet<ContentHash>> {
    let mut live = BTreeSet::from([hash]);
    if let Some(manifest) = read_object::<BuildManifest>(layout, hash)? {
        for hash in manifest.unit_outputs {
            live.insert(hash);
            if let Some(output) = read_object::<UnitOutputEntry>(layout, hash)? {
                live.extend(output.objects.into_values());
            }
        }
    }
    Ok(live)
}

fn entries(dir: &Path) -> CargoResult<BTreeMap<ContentHash, PathBuf>> {
    let mut entries = BTreeMap::new();
    if dir.try_exists()? {
        for entry in WalkDir::new(dir)
            .follow_root_links(false)
            .min_depth(2)
            .max_depth(2)
        {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.into_path();
            if let Some(prefix) = path
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                && prefix.len() == 2
                && let Some(suffix) = path.file_name().and_then(|s| s.to_str())
                && let Ok(hash) = ContentHash::from_hex(&format!("{prefix}{suffix}"))
            {
                entries.insert(hash, path);
            }
        }
    }
    Ok(entries)
}

/// Storage directories are owned by Cargo. Never follow a link in place
/// of an object partition or index directory.
fn check_directory(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid storage directory `{}`", path.display()),
        ));
    }
    Ok(())
}

fn check_partition(path: &Path) -> io::Result<()> {
    for dir in path
        .ancestors()
        .skip(1)
        .take(2)
        .filter(|p| !p.as_os_str().is_empty())
    {
        check_directory(dir)?;
    }
    Ok(())
}

fn open_regular(path: &Path) -> io::Result<File> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected regular storage file",
        ));
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected regular storage file",
        ));
    }
    Ok(file)
}

fn read_limited(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    check_partition(path)?;
    let mut bytes = Vec::new();
    open_regular(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "storage file too large",
        ));
    }
    Ok(bytes)
}

fn read_object<T: DeserializeOwned>(
    layout: &SharedStorageLayout,
    hash: ContentHash,
) -> CargoResult<Option<T>> {
    match read_limited(&layout.object_path(hash), 64 << 20) {
        Ok(bytes) if ContentHash::of_bytes(&bytes) == hash => {
            Ok(serde_json::from_slice(&bytes).ok())
        }
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn put(dir: &Path, bytes: &[u8]) -> ContentHash {
        let hash = ContentHash::of_bytes(bytes);
        let path = hash.partitioned_path(dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        hash
    }

    #[test]
    fn build_limits_charge_shared_members_once() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SharedStorageLayout::new(dir.path());
        let objects = &layout.objects;
        let member = put(objects, b"shared");
        for n in 1..=2 {
            let output = json!({"objects": {format!("output{n}"): member}});
            let unit = put(objects, &serde_json::to_vec(&output).unwrap());
            let build = json!({"unit_outputs": [unit]});
            let root = put(objects, &serde_json::to_vec(&build).unwrap());
            let path = root.partitioned_path(&layout.build_index);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, n.to_string()).unwrap();
        }
        let total = entries(objects)
            .unwrap()
            .values()
            .map(|path| path.metadata().unwrap().len())
            .sum();
        assert!(garbage(&layout, None, Some(total)).unwrap().is_empty());
        for removed in [
            garbage(&layout, Some(2), None),
            garbage(&layout, None, Some(total - 1)),
        ] {
            let removed = removed.unwrap();
            assert_eq!(removed.len(), 3);
            assert!(!removed.contains(&layout.object_path(member)));
        }
        assert_eq!(garbage(&layout, None, Some(0)).unwrap().len(), 7);
    }

    #[test]
    fn active_staging_excludes_collectors() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SharedStorageLayout::new(dir.path());
        let barrier = std::sync::Barrier::new(2);
        let staging = layout.staging.join("partial");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let _pin = locking::lock(&layout.gc_lock, crate::util::flock::lock_shared).unwrap();
                fs::create_dir_all(&staging).unwrap();
                barrier.wait();
                barrier.wait();
            });
            barrier.wait();
            let held = locking::try_lock_exclusive(&layout.gc_lock);
            barrier.wait();
            assert!(held.unwrap().is_none());
        });
        let _collector = locking::try_lock_exclusive(&layout.gc_lock)
            .unwrap()
            .unwrap();
        assert!(
            locking::try_lock_exclusive(&layout.gc_lock)
                .unwrap()
                .is_none()
        );
        assert_eq!(garbage(&layout, None, None).unwrap(), [staging]);
    }
}
