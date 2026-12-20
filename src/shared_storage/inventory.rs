//! On-demand accounting under the same lock and reachability rules as GC.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use super::{
    Record, SharedStorageLayout, StorageReport, build_objects, check_directory, entries,
    entries_with_suffix, locking, named_objects, tier,
};
use crate::CargoResult;

#[derive(Debug, Default, serde::Serialize)]
pub struct StorageInventory {
    pub storage: StorageReport,
    /// Unix block counts, once per inode. Shared extents can still overlap.
    pub allocated_content_bytes: Option<u64>,
    /// Logical content charged once per referring root.
    pub referenced_content_bytes: u64,
    /// Logical content charged once across all roots.
    pub unique_referenced_content_bytes: u64,
    /// Distinct references to absent records in the traversable graph.
    pub missing_records: u64,
}

enum Detail {
    Counts,
    Reachability,
}

pub(super) fn report(root: &Path) -> CargoResult<StorageReport> {
    Ok(scan(root, Detail::Counts)?.storage)
}

/// Trace local roots without fetching, repairing or touching last-use times.
/// As with GC, a missing or damaged manifest can obscure further references.
/// Invalid index schemas or unreadable directories fail the scan.
pub fn inventory(root: &Path) -> CargoResult<StorageInventory> {
    scan(root, Detail::Reachability)
}

fn scan(root: &Path, detail: Detail) -> CargoResult<StorageInventory> {
    let mut result = StorageInventory {
        allocated_content_bytes: cfg!(unix).then_some(0),
        ..StorageInventory::default()
    };
    if !root.try_exists()? {
        return Ok(result);
    }
    check_directory(root)?;
    let layout = SharedStorageLayout::new(root);
    let Some(_exclusive) = locking::try_lock_exclusive(&layout.gc_lock)? else {
        anyhow::bail!("shared storage is in use, try again when builds have finished");
    };
    let objects = entries(&layout.objects)?;
    let manifests = entries(&layout.manifests)?;
    let builds = entries(&layout.build_index)?;
    let named = entries_with_suffix(&layout.index, ".json")?;
    result.storage = StorageReport {
        build_roots: builds.len(),
        named_roots: named.len(),
        objects: objects.len(),
        manifests: manifests.len(),
        content_bytes: 0,
        pending_uploads: tier::pending_uploads(root)?,
    };
    let mut sizes = BTreeMap::new();
    let mut allocation = Allocation::default();
    let records = objects
        .into_iter()
        .map(|(h, p)| (Record::Object(h), p))
        .chain(manifests.into_iter().map(|(h, p)| (Record::Manifest(h), p)));
    for (record, path) in records {
        let meta = path.symlink_metadata()?;
        result.storage.content_bytes = result.storage.content_bytes.saturating_add(meta.len());
        if matches!(detail, Detail::Reachability) {
            sizes.insert(record, meta.len());
            allocation.add(&meta);
        }
    }
    if matches!(detail, Detail::Counts) {
        return Ok(result);
    }
    result.allocated_content_bytes = cfg!(unix).then_some(allocation.bytes);
    let mut seen = BTreeSet::new();
    let roots = builds
        .into_keys()
        .map(|hash| build_objects(&layout, hash))
        .chain(named.values().map(|path| named_objects(&layout, path)));
    for closure in roots {
        for record in closure? {
            let size = sizes.get(&record);
            if let Some(bytes) = size {
                result.referenced_content_bytes =
                    result.referenced_content_bytes.saturating_add(*bytes);
            }
            if seen.insert(record) {
                match size {
                    Some(bytes) => {
                        result.unique_referenced_content_bytes = result
                            .unique_referenced_content_bytes
                            .saturating_add(*bytes)
                    }
                    None => result.missing_records += 1,
                }
            }
        }
    }
    Ok(result)
}

#[derive(Default)]
struct Allocation {
    bytes: u64,
    #[cfg(unix)]
    linked: BTreeSet<(u64, u64)>,
}

impl Allocation {
    #[cfg(unix)]
    fn add(&mut self, meta: &fs::Metadata) {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() == 1 || self.linked.insert((meta.dev(), meta.ino())) {
            self.bytes = self.bytes.saturating_add(meta.blocks().saturating_mul(512));
        }
    }

    #[cfg(not(unix))]
    fn add(&mut self, _: &fs::Metadata) {}
}
