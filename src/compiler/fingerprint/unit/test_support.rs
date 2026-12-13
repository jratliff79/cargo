//! Fixtures shared by unit and job queue tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::compiler::shared_storage::SharedStorage;

/// A unit and its files for testing writes and publication.
pub(in crate::compiler) struct TestUnit {
    pub(in crate::compiler) hash_path: PathBuf,
    pub(in crate::compiler) message_cache_path: PathBuf,
    pub(in crate::compiler) output_hash_path: PathBuf,
    pub(in crate::compiler) out_dir: PathBuf,
}

impl TestUnit {
    pub(in crate::compiler) fn new(dir: &Path) -> Self {
        let out_dir = dir.join("out");
        fs::create_dir_all(&out_dir).unwrap();
        Self {
            hash_path: dir.join("lib-foo"),
            message_cache_path: dir.join("output-lib-foo"),
            output_hash_path: dir.join("output-hash"),
            out_dir,
        }
    }

    /// Writes the files left behind by a previous build.
    pub(in crate::compiler) fn seed_previous_build(&self) {
        fs::write(&self.hash_path, "0123456789abcdef").unwrap();
        fs::write(&self.message_cache_path, "old diagnostics").unwrap();
        fs::write(&self.output_hash_path, "old reference").unwrap();
    }
}

/// The outputs of the unit that a test writes.
pub(in crate::compiler) enum TestUnitOutputs {
    /// A build script run, which keeps its outputs.
    BuildScriptRun,
    /// A unit that caches diagnostics, and never uses shared storage.
    Diagnostics,
    /// A unit that could use shared storage, which is disabled or unavailable.
    Unstored,
    /// A unit that caches diagnostics and stores its output directory.
    Stored(Arc<SharedStorage>),
}

pub(super) fn storage(dir: &Path) -> Arc<SharedStorage> {
    Arc::new(SharedStorage::for_test(dir))
}
