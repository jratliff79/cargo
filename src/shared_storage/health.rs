//! Opt-in local store events. Each Cargo context owns its counters and
//! shares them with its store workers. No paths or keys are retained.

use std::sync::{Arc, Mutex, OnceLock};

/// Counts observations, so a damaged record can be seen more than once.
/// Corruption requires a contents mismatch. An unreadable file or an
/// unsupported schema is not evidence that stored bytes have changed.
#[derive(Clone, Copy, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub(crate) struct Health {
    pub object_corruptions: u64,
    pub manifest_corruptions: u64,
    pub object_repairs: u64,
    pub manifest_repairs: u64,
    pub missing_objects: u64,
    pub missing_manifests: u64,
    pub invalid_indexes: u64,
    pub read_failures: u64,
    pub write_failures: u64,
    pub gc_runs: u64,
    pub gc_skipped_busy: u64,
    pub gc_failures: u64,
    pub evicted_roots: u64,
    pub removed_records: u64,
    pub removed_content_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Recorder(OnceLock<Arc<Mutex<Health>>>);

impl Recorder {
    /// Enable before opening a store. Clones made while disabled stay inert.
    pub(crate) fn enable(&self) {
        self.0.get_or_init(Default::default);
    }

    pub(super) fn enabled(&self) -> bool {
        self.0.get().is_some()
    }

    pub(super) fn record(&self, update: impl FnOnce(&mut Health)) {
        if let Some(counters) = self.0.get() {
            update(&mut counters.lock().unwrap_or_else(|err| err.into_inner()));
        }
    }

    /// Drain the interval atomically, including events from worker threads.
    pub(crate) fn take(&self) -> Health {
        let mut result = Health::default();
        self.record(|counters| result = std::mem::take(counters));
        result
    }
}

impl Health {
    pub(crate) fn add(&mut self, other: &Self) {
        self.object_corruptions = self
            .object_corruptions
            .saturating_add(other.object_corruptions);
        self.manifest_corruptions = self
            .manifest_corruptions
            .saturating_add(other.manifest_corruptions);
        self.object_repairs = self.object_repairs.saturating_add(other.object_repairs);
        self.manifest_repairs = self.manifest_repairs.saturating_add(other.manifest_repairs);
        self.missing_objects = self.missing_objects.saturating_add(other.missing_objects);
        self.missing_manifests = self
            .missing_manifests
            .saturating_add(other.missing_manifests);
        self.invalid_indexes = self.invalid_indexes.saturating_add(other.invalid_indexes);
        self.read_failures = self.read_failures.saturating_add(other.read_failures);
        self.write_failures = self.write_failures.saturating_add(other.write_failures);
        self.gc_runs = self.gc_runs.saturating_add(other.gc_runs);
        self.gc_skipped_busy = self.gc_skipped_busy.saturating_add(other.gc_skipped_busy);
        self.gc_failures = self.gc_failures.saturating_add(other.gc_failures);
        self.evicted_roots = self.evicted_roots.saturating_add(other.evicted_roots);
        self.removed_records = self.removed_records.saturating_add(other.removed_records);
        self.removed_content_bytes = self
            .removed_content_bytes
            .saturating_add(other.removed_content_bytes);
    }
}
