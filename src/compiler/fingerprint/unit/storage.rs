//! Local references to unit output directories in shared storage.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use cargo_util::paths;
use tracing::debug;

#[cfg(test)]
use super::test_support::{TestUnit, TestUnitOutputs};
use crate::compiler::job_queue::JobState;
use crate::compiler::layout::BuildDirAccess;
use crate::compiler::shared_storage::SharedStorage;
use crate::compiler::{BuildRunner, Unit, Work, remove_stale_file};
use crate::util::errors::CargoResult;

/// What a fresh unit may do when its output directory is missing from
/// shared storage.
enum FreshStoragePolicy {
    /// Only record a valid reference to stored outputs.
    RegisterOnly,
    /// Store the output directory again and replace the local reference.
    AllowRepair,
}

/// A local file containing the hash of a stored output directory.
struct UnitOutputReference {
    path: PathBuf,
}

impl UnitOutputReference {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn read(&self) -> CargoResult<Option<String>> {
        match std::fs::read_to_string(&self.path) {
            Ok(hash) => Ok(Some(hash)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => {
                Err(err).with_context(|| format!("failed to read `{}`", self.path.display()))
            }
        }
    }

    fn remove(&self) -> CargoResult<()> {
        remove_stale_file(&self.path)
    }

    fn write(&self, hash: &str) -> CargoResult<()> {
        paths::write(&self.path, hash.as_bytes())
    }
}

/// The local storage reference to remove before rebuilding a unit.
pub(super) struct UnitStorageMutation {
    reference: UnitOutputReference,
    /// How to store the new output directory, if shared storage is available.
    dedup: Option<UnitOutputDedup>,
}

impl UnitStorageMutation {
    #[cfg(test)]
    pub(super) fn for_test(unit: &TestUnit, outputs: TestUnitOutputs) -> Option<Self> {
        let dedup = match outputs {
            TestUnitOutputs::BuildScriptRun | TestUnitOutputs::Diagnostics => return None,
            TestUnitOutputs::Unstored => None,
            TestUnitOutputs::Stored(storage) => Some(UnitOutputDedup {
                out_dir: unit.out_dir.clone(),
                storage,
            }),
        };
        Some(Self {
            reference: UnitOutputReference::new(unit.output_hash_path.clone()),
            dedup,
        })
    }

    pub(super) fn for_unit(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        if !may_have_storage_output(unit) {
            return None;
        }
        let files = build_runner.files();
        Some(Self {
            reference: UnitOutputReference::new(files.output_hash_path(unit)),
            dedup: files
                .shared_storage()
                .map(|storage| UnitOutputDedup::new(build_runner, unit, storage)),
        })
    }

    /// Removes the previous reference even when shared storage is disabled
    /// for this build. Only a unit with storage can publish a replacement.
    pub(super) fn remove(self) -> CargoResult<Option<UnitStoragePublisher>> {
        self.reference.remove()?;
        Ok(self.dedup.map(|dedup| UnitStoragePublisher {
            reference: self.reference,
            dedup,
        }))
    }
}

/// How to store the output directory of a unit in shared storage.
struct UnitOutputDedup {
    out_dir: PathBuf,
    storage: Arc<SharedStorage>,
}

impl UnitOutputDedup {
    fn new(build_runner: &BuildRunner<'_, '_>, unit: &Unit, storage: Arc<SharedStorage>) -> Self {
        Self {
            out_dir: build_runner.files().out_dir(unit),
            storage,
        }
    }
}

/// Stores the output directory of a unit in shared storage and records the
/// local reference to it.
#[must_use]
pub(in crate::compiler) struct UnitStoragePublisher {
    reference: UnitOutputReference,
    dedup: UnitOutputDedup,
}

/// The result of [`UnitStoragePublisher::publish`].
#[must_use]
pub(super) enum UnitStoragePublicationOutcome {
    /// The output directory is stored and the local reference names it.
    Published { hash: String },
    /// Storing the output directory failed and was logged. Shared storage is
    /// optional, so the unit continues without a reference.
    DeduplicationFailed,
}

impl UnitStoragePublisher {
    /// Creates a publisher for a fresh unit whose output directory is not in
    /// shared storage, if `policy` allows the unit to repair that.
    ///
    /// `make_dedup` is only called if it does.
    fn for_fresh_miss(
        policy: FreshStoragePolicy,
        reference: UnitOutputReference,
        make_dedup: impl FnOnce() -> UnitOutputDedup,
    ) -> Option<Self> {
        match policy {
            FreshStoragePolicy::RegisterOnly => {
                debug!(path = %reference.path.display(), "skipping storage repair without exclusive directory access");
                None
            }
            FreshStoragePolicy::AllowRepair => Some(Self {
                reference,
                dedup: make_dedup(),
            }),
        }
    }

    #[tracing::instrument(skip_all)]
    pub(super) fn publish(self) -> CargoResult<UnitStoragePublicationOutcome> {
        let UnitOutputDedup { out_dir, storage } = self.dedup;
        let output_hash = match storage.insert_or_dedup_out_dir(&out_dir) {
            Ok(output_hash) => output_hash,
            Err(err) => {
                debug!(?out_dir, ?err, "failed to insert file into object storage");
                return Ok(UnitStoragePublicationOutcome::DeduplicationFailed);
            }
        };
        self.reference.write(&output_hash)?;
        Ok(UnitStoragePublicationOutcome::Published { hash: output_hash })
    }

    /// Runs `body`, the work of a fresh unit, and then stores the unit's
    /// output directory and records the reference to it.
    pub(in crate::compiler) fn repair_after(self, body: Work) -> Work {
        Work::new(move |state| {
            body.call(state)?;
            self.publish()?.register(state);
            Ok(())
        })
    }
}

impl UnitStoragePublicationOutcome {
    /// Records a stored output directory for the build manifest.
    pub(super) fn register(self, state: &JobState<'_, '_>) {
        match self {
            Self::Published { hash } => state.add_object_storage_output(hash),
            Self::DeduplicationFailed => {}
        }
    }
}

/// Whether the output directory of a unit can be stored in shared storage,
/// by this build or an earlier one.
fn may_have_storage_output(unit: &Unit) -> bool {
    // Local units change frequently and leave behind objects unlikely to be reused.
    !unit.is_local()
        // Build scripts can edit files left in OUT_DIR by a previous run.
        // With hard links, those edits would also change the stored files.
        && !unit.mode.is_run_custom_build()
}

/// Checks whether the output directory of a fresh unit is in shared storage.
///
/// A valid reference to a stored output directory is recorded for the build
/// manifest. Only the exclusive build directory holder can replace files
/// and write a new reference after the fresh unit's work has run.
pub(in crate::compiler) fn prepare_fresh_storage(
    build_runner: &mut BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<Option<UnitStoragePublisher>> {
    if !may_have_storage_output(unit) {
        return Ok(None);
    }
    let Some(storage) = build_runner.files().shared_storage() else {
        return Ok(None);
    };
    let reference = UnitOutputReference::new(build_runner.files().output_hash_path(unit));

    // Garbage collection may have removed the object since the last build.
    // Only register a reference if its object still exists.
    if let Some(hash) = reference.read()?
        && storage.unit_output_exists(&hash)
    {
        build_runner.object_storage_outputs.insert(hash);
        return Ok(None);
    }

    // A skipped exclusive request still permits ordinary compilation, but
    // cannot protect a repair against readers of these fresh outputs.
    let policy = match build_runner.files().layout(unit.kind).build_dir().access() {
        BuildDirAccess::Exclusive { .. } => FreshStoragePolicy::AllowRepair,
        BuildDirAccess::Shared { .. } | BuildDirAccess::Skipped { .. } => {
            FreshStoragePolicy::RegisterOnly
        }
    };
    Ok(UnitStoragePublisher::for_fresh_miss(
        policy,
        reference,
        || UnitOutputDedup::new(build_runner, unit, storage),
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;

    use super::super::test_support::storage;
    use super::*;

    /// A log written by a test.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Log {
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
    }

    impl Log {
        /// Runs `f`, logging its events at the debug level and above.
        fn capture<T>(&self, f: impl FnOnce() -> T) -> T {
            let log = self.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .with_writer(move || log.clone())
                .finish();
            tracing::subscriber::with_default(subscriber, f)
        }

        fn count(&self, message: &str) -> usize {
            String::from_utf8_lossy(&self.0.lock().unwrap())
                .matches(message)
                .count()
        }
    }

    #[test]
    fn fresh_miss_repairs_only_when_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        SharedStorage::write_test_output(unit.out_dir.join("libfoo.rlib"), "artifact");
        let storage = storage(dir.path());
        let reference = UnitOutputReference::new(unit.output_hash_path.clone());
        let recipes = Mutex::new(0);
        let for_fresh_miss = |policy| {
            UnitStoragePublisher::for_fresh_miss(
                policy,
                UnitOutputReference::new(unit.output_hash_path.clone()),
                || {
                    *recipes.lock().unwrap() += 1;
                    UnitOutputDedup {
                        out_dir: unit.out_dir.clone(),
                        storage: Arc::clone(&storage),
                    }
                },
            )
        };

        // A shared reader does not even prepare to repair the miss.
        let log = Log::default();
        assert!(
            log.capture(|| for_fresh_miss(FreshStoragePolicy::RegisterOnly))
                .is_none()
        );
        assert_eq!(log.count("skipping storage repair"), 1);
        assert_eq!(*recipes.lock().unwrap(), 0);
        let publisher = for_fresh_miss(FreshStoragePolicy::AllowRepair).unwrap();
        assert_eq!(*recipes.lock().unwrap(), 1);

        // The destination became unwritable after the miss was established.
        fs::create_dir(&unit.output_hash_path).unwrap();
        let err = publisher.publish().err().unwrap();
        assert_eq!(
            err.to_string(),
            format!("failed to write `{}`", unit.output_hash_path.display())
        );
        fs::remove_dir(&unit.output_hash_path).unwrap();

        assert!(reference.read().unwrap().is_none());
        let publisher = for_fresh_miss(FreshStoragePolicy::AllowRepair).unwrap();
        let UnitStoragePublicationOutcome::Published { hash } = publisher.publish().unwrap() else {
            panic!("publication failed");
        };
        assert_eq!(reference.read().unwrap().as_ref(), Some(&hash));
        assert!(storage.unit_output_exists(&hash));
    }

    #[test]
    fn output_hash_publication() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        SharedStorage::write_test_output(unit.out_dir.join("libfoo.rlib"), "artifact");
        let storage_root = dir.path().join("storage");
        let storage = storage(dir.path());
        let publisher = || UnitStoragePublisher {
            reference: UnitOutputReference::new(unit.output_hash_path.clone()),
            dedup: UnitOutputDedup {
                out_dir: unit.out_dir.clone(),
                storage: Arc::clone(&storage),
            },
        };

        // Optional storage that cannot be used is skipped, and logged once.
        fs::write(storage_root.join("objects"), "obstruction").unwrap();
        let log = Log::default();
        let outcome = log.capture(|| publisher().publish().unwrap());
        assert!(matches!(
            outcome,
            UnitStoragePublicationOutcome::DeduplicationFailed
        ));
        assert_eq!(log.count("failed to insert file into object storage"), 1);
        assert!(!unit.output_hash_path.exists());
        fs::remove_file(storage_root.join("objects")).unwrap();

        // A failure to write the local reference is an error.
        fs::create_dir(&unit.output_hash_path).unwrap();
        let err = publisher().publish().err().unwrap();
        assert_eq!(
            err.to_string(),
            format!("failed to write `{}`", unit.output_hash_path.display())
        );
        fs::remove_dir(&unit.output_hash_path).unwrap();

        let UnitStoragePublicationOutcome::Published { hash } = publisher().publish().unwrap()
        else {
            panic!("publication failed");
        };
        assert_eq!(
            hash,
            storage.insert_or_dedup_out_dir(&unit.out_dir).unwrap()
        );
        assert_eq!(fs::read_to_string(&unit.output_hash_path).unwrap(), hash);
        assert!(storage.unit_output_exists(&hash));
    }
}
