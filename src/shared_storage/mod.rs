//! Local content-addressed storage.
//!
//! Every open store holds one shared lock, from before lookup or staging until
//! after publication. Thus a tree of any size costs one descriptor. A manual
//! collection skips an active store. Exclusive access spans both the liveness
//! scan and deletion, so a successful publication cannot race a stale sweep.
//! Older collectors ignore this version directory. Keep the old data separate
//! since those collectors do not honor the lock.

pub(crate) mod analysis;
pub(crate) mod build_cache;
pub(crate) mod health;
mod inventory;
pub use inventory::{StorageInventory, inventory};
pub(crate) mod keys;
pub(crate) mod layout;
pub(crate) mod locking;
pub(crate) mod source;
#[allow(
    dead_code,
    reason = "private named-root APIs are used by optional cache clients"
)]
pub(crate) mod store;
pub(crate) mod tier;
#[allow(dead_code, reason = "tree snapshots have no production client yet")]
mod tree;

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

/// Logical sizes and counts of the records managed by local storage GC.
/// Staging, locks and provider data are excluded.
#[derive(Debug, Default, serde::Serialize)]
pub struct StorageReport {
    pub build_roots: usize,
    pub named_roots: usize,
    pub objects: usize,
    pub manifests: usize,
    pub content_bytes: u64,
    pub pending_uploads: usize,
}

/// Publish durable requests for the selected destination without resolving
/// a workspace or opening the cache for collection.
pub fn flush(gctx: &crate::GlobalContext, root: &Path) -> CargoResult<()> {
    let wait = tier::publication_wait(gctx)?.unwrap_or(std::time::Duration::from_secs(30));
    let mut store = store::Store::open_with_health(root, &gctx.storage_health)?;
    store.observer = gctx.cache_observer().cloned();
    let store = std::sync::Arc::new(store);
    let worker = tier::Persistence::start(gctx, store)?.ok_or_else(|| {
        anyhow::anyhow!("storage publication requires an enabled storage destination")
    })?;
    worker.finish(wait)
}

/// Sample one consistent, idle store without opening a provider or decoding
/// user-controlled manifests. Never create a missing cache for a report.
pub fn report(root: &Path) -> CargoResult<StorageReport> {
    inventory::report(root)
}

/// Collect shared storage without holding the package cache lock.
pub fn collect(root: &Path, opts: &GcOpts, clean: &mut CleanContext<'_>) -> CargoResult<()> {
    collect_inner(root, opts, clean).inspect_err(|_| {
        if !clean.dry_run {
            clean.gctx.storage_health.record(|h| h.gc_failures += 1);
        }
    })
}

fn collect_inner(root: &Path, opts: &GcOpts, clean: &mut CleanContext<'_>) -> CargoResult<()> {
    let health = &clean.gctx.storage_health;
    if !root.try_exists()? {
        return Ok(());
    }
    check_directory(root)?;
    let layout = SharedStorageLayout::new(root);
    let Some(_exclusive) = locking::try_lock_exclusive(&layout.gc_lock)? else {
        if !clean.dry_run {
            health.record(|h| h.gc_skipped_busy += 1);
        }
        tracing::debug!("shared storage in use, skipping collection");
        return Ok(());
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let cutoff = opts
        .max_shared_storage_age
        .map(|age| now.saturating_sub(age.as_millis()));
    let paths = garbage(&layout, cutoff, opts.max_shared_storage_size)?;
    if clean.dry_run || !health.enabled() {
        return clean.remove_paths(&paths);
    }
    health.record(|h| h.gc_runs += 1);
    clean.remove_paths_observed(&paths, |path, meta| {
        if path.starts_with(&layout.index) || path.starts_with(&layout.build_index) {
            health.record(|h| h.evicted_roots += 1);
        } else if path.starts_with(&layout.objects) || path.starts_with(&layout.manifests) {
            health.record(|h| {
                h.removed_records += 1;
                h.removed_content_bytes = h.removed_content_bytes.saturating_add(meta.len());
            });
        }
    })
}

struct Root {
    used: u128,
    path: PathBuf,
    kind: RootKind,
}

enum RootKind {
    Build(ContentHash),
    Named(ContentHash),
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Record {
    Object(ContentHash),
    Manifest(ContentHash),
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
        roots.push(Root {
            used,
            path,
            kind: RootKind::Build(hash),
        });
    }
    for (hash, path) in entries_with_suffix(&layout.index, ".json")? {
        let used = path
            .symlink_metadata()?
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        roots.push(Root {
            used,
            path,
            kind: RootKind::Named(hash),
        });
    }
    roots.sort_unstable_by(|a, b| b.used.cmp(&a.used).then_with(|| a.path.cmp(&b.path)));
    // The exclusive store lock rules out active writers and lease owners.
    let locks = layout.index_locks.parent().unwrap();
    if locks.try_exists()? {
        check_directory(locks)?;
        remove.extend(entries_with_suffix(&layout.index_locks, ".lock")?.into_values());
        remove.extend(entries_with_suffix(&layout.leases, ".lock")?.into_values());
    }
    let mut objects: BTreeMap<_, _> = entries(&layout.objects)?
        .into_iter()
        .map(|(h, p)| (Record::Object(h), p))
        .collect();
    objects.extend(
        entries(&layout.manifests)?
            .into_iter()
            .map(|(h, p)| (Record::Manifest(h), p)),
    );
    let mut live = BTreeSet::new();
    let mut retained_uploads = BTreeSet::new();
    let has_outbox = layout.root.join(".outbox").try_exists()?;
    let mut remaining = limit.unwrap_or(u64::MAX);
    for root in roots {
        if cutoff.is_some_and(|cutoff| root.used < cutoff) || remaining == 0 {
            remove.push(root.path);
            continue;
        }
        let closure = match root.kind {
            RootKind::Build(hash) => build_objects(layout, hash)?,
            RootKind::Named(_) => named_objects(layout, &root.path)?,
        };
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
            if has_outbox && let RootKind::Named(key) = root.kind {
                // A bounded index can drop an old manifest without evicting
                // the index. Another key retaining it cannot revive the upload.
                for record in &closure {
                    if let Record::Manifest(entry) = record {
                        retained_uploads.insert((key, *entry));
                    }
                }
            }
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
    if has_outbox {
        tier::collect_obsolete_intents(&layout.root, &retained_uploads, &mut remove)?;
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

fn build_objects(layout: &SharedStorageLayout, hash: ContentHash) -> CargoResult<BTreeSet<Record>> {
    let mut live = BTreeSet::from([Record::Object(hash)]);
    if let Some(manifest) = read_object::<BuildManifest>(layout, hash)? {
        for hash in manifest.unit_outputs {
            live.insert(Record::Object(hash));
            if let Some(output) = read_object::<UnitOutputEntry>(layout, hash)? {
                live.extend(output.objects.into_values().map(Record::Object));
            }
        }
    }
    Ok(live)
}

fn named_objects(layout: &SharedStorageLayout, path: &Path) -> CargoResult<BTreeSet<Record>> {
    let mut live = BTreeSet::new();
    let index = store::decode_index(&read_limited(path, store::MAX_INDEX)?)?;
    for candidate in index.candidates {
        let hash = candidate.entry;
        if !live.insert(Record::Manifest(hash)) {
            continue;
        }
        let bytes = match read_limited(&layout.manifest_path(hash), store::MAX_MANIFEST) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        if ContentHash::of_bytes(&bytes) == hash {
            let manifest: store::ManifestFiles = store::decode_manifest(&bytes)?;
            live.extend(
                manifest
                    .files
                    .values()
                    .map(|file| Record::Object(file.hash)),
            );
        }
    }
    Ok(live)
}

fn entries(dir: &Path) -> CargoResult<BTreeMap<ContentHash, PathBuf>> {
    entries_with_suffix(dir, "")
}

fn entries_with_suffix(dir: &Path, extension: &str) -> CargoResult<BTreeMap<ContentHash, PathBuf>> {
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
                && let Some(suffix) = suffix.strip_suffix(extension)
                && let Ok(hash) = ContentHash::from_hex(&format!("{prefix}{suffix}"))
            {
                entries.insert(hash, path);
            }
        }
    }
    Ok(entries)
}

/// Windows resolves device names even with an extension. Trailing dots,
/// spaces and alternate data streams can also alias a different output.
pub(crate) fn valid_windows_component(name: &str) -> bool {
    let stem = name.split('.').next().unwrap().trim_end_matches(' ');
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains([':', '/', '\\', '"', '<', '>', '|', '?', '*'])
        && !name.bytes().any(|b| b < 32)
        && !crate::util::restricted_names::is_windows_reserved(stem)
        && !stem.eq_ignore_ascii_case("conin$")
        && !stem.eq_ignore_ascii_case("conout$")
        && !stem.strip_suffix(['¹', '²', '³']).is_some_and(|prefix| {
            prefix.eq_ignore_ascii_case("com") || prefix.eq_ignore_ascii_case("lpt")
        })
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
    fn windows_output_names_reject_aliases() {
        for name in [
            "Nul.rs",
            "LPT1",
            "com³.txt",
            "con .txt",
            "CONOUT$",
            "file:stream",
            "a.",
            "b ",
            "a?b",
        ] {
            assert!(!valid_windows_component(name), "{name}");
        }
        for name in ["console", "a.b.c", ".metadata", "auxiliary", "lpt10"] {
            assert!(valid_windows_component(name), "{name}");
        }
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
        let usage = inventory(dir.path()).unwrap();
        assert_eq!(usage.storage.content_bytes, total);
        assert_eq!(usage.unique_referenced_content_bytes, total);
        assert_eq!(usage.referenced_content_bytes, total + 6);
        assert_eq!(usage.missing_records, 0);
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
    fn inventory_and_collection_count_only_local_records() -> CargoResult<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("store");
        assert_eq!(inventory(&root)?.storage.objects, 0);
        assert!(!root.exists());
        let store = store::Store::open(&root)?;
        let layout = store.layout.clone();
        let gctx = crate::GlobalContext::default()?;
        gctx.storage_health.enable();
        let opts = GcOpts {
            max_shared_storage_size: Some(0),
            ..GcOpts::default()
        };
        let mut clean = CleanContext::new(&gctx);
        assert!(inventory(&root).is_err());
        collect(&root, &opts, &mut clean)?;
        assert_eq!(gctx.storage_health.take().gc_skipped_busy, 1);

        let orphan = put(&layout.objects, b"orphan");
        let key = keys::LookupKey::from_hash(orphan);
        let path = layout.index_entry(key);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"unknown")?;
        drop(store);
        assert_eq!(report(&root)?.named_roots, 1);
        assert!(inventory(&root).is_err());
        assert!(collect(&root, &GcOpts::default(), &mut clean).is_err());
        assert_eq!(gctx.storage_health.take().gc_failures, 1);
        fs::write(
            path,
            serde_json::to_vec(&store::Index {
                candidates: vec![store::Candidate::unconditional(orphan)],
            })?,
        )?;
        let usage = inventory(&root)?;
        assert_eq!(usage.missing_records, 1);
        assert_eq!(usage.unique_referenced_content_bytes, 0);
        assert_eq!(usage.storage.content_bytes, 6);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = layout.object_path(orphan).metadata()?;
            assert_eq!(usage.allocated_content_bytes, Some(meta.blocks() * 512));
        }
        fs::write(layout.staging.join("partial"), b"staged")?;
        clean.dry_run = true;
        collect(&root, &opts, &mut clean)?;
        assert_eq!(gctx.storage_health.take().gc_runs, 0);
        clean.dry_run = false;
        collect(&root, &opts, &mut clean)?;
        let gc = gctx.storage_health.take();
        assert_eq!(gc.gc_runs, 1);
        assert_eq!(gc.evicted_roots, 1);
        assert_eq!(gc.removed_records, 1);
        assert_eq!(gc.removed_content_bytes, 6);
        assert_eq!(inventory(&root)?.storage.content_bytes, 0);
        Ok(())
    }

    #[test]
    fn intents_follow_retained_named_roots() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SharedStorageLayout::new(dir.path());
        let key = ContentHash::of_bytes(b"inputs");
        let index = key.partitioned_path_with_ext(&layout.index, ".json");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(
            &index,
            serde_json::to_vec(&store::Index {
                candidates: vec![store::Candidate::unconditional(key)],
            })
            .unwrap(),
        )
        .unwrap();
        let outbox = dir.path().join(".outbox").join(key.to_string());
        fs::create_dir_all(&outbox).unwrap();
        let bytes =
            serde_json::to_vec(&json!({"key": key, "entry": key, "candidate": key})).unwrap();
        let path = outbox.join(format!("{}.json", ContentHash::of_bytes(&bytes)));
        fs::write(&path, &bytes).unwrap();
        fs::write(outbox.join("other.json"), &bytes).unwrap();
        assert!(garbage(&layout, None, None).unwrap().is_empty());
        assert_eq!(
            garbage(&layout, None, Some(0)).unwrap(),
            [index, path.clone()]
        );
        assert!(path.exists(), "planning a collection must be read-only");
    }

    #[test]
    fn garbage_includes_reclaimable_leases() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SharedStorageLayout::new(dir.path());
        let key = ContentHash::of_bytes(b"inputs");
        let path = key.partitioned_path_with_ext(&layout.leases, ".lock");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"").unwrap();
        assert_eq!(garbage(&layout, None, None).unwrap(), [path]);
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
