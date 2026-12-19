//! Local references to unit output directories in shared storage.

use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use blake3::Hash;
use tracing::debug;

#[cfg(test)]
use super::test_support::{TestUnit, TestUnitOutputs};
use crate::compiler::inspection::UnitRead;
use crate::compiler::layout::BuildDirAccess;
use crate::compiler::shared_storage::{Lookup, SharedStorage};
use crate::compiler::{BuildRunner, Unit, remove_stale_file};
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

    fn read(&self) -> CargoResult<Lookup<Hash>> {
        let read = || -> io::Result<Lookup<Hash>> {
            let metadata = self.path.symlink_metadata()?;
            if metadata.is_dir() {
                return Err(io::ErrorKind::IsADirectory.into());
            }
            if !metadata.is_file() {
                return Ok(Lookup::Invalid);
            }
            let file = std::fs::File::open(&self.path)?;
            let mut bytes = Vec::with_capacity(65);
            file.take(65).read_to_end(&mut bytes)?;
            Ok(match Hash::from_hex(bytes) {
                Ok(hash) => Lookup::Verified(hash),
                Err(_) => Lookup::Invalid,
            })
        };
        match read() {
            Ok(result) => Ok(result),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Lookup::Missing),
            Err(err) => {
                Err(err).with_context(|| format!("failed to read `{}`", self.path.display()))
            }
        }
    }

    fn remove(&self) -> CargoResult<()> {
        remove_stale_file(&self.path)
    }

    fn write(&self, hash: &str) -> CargoResult<()> {
        // Replace the reference itself, even if it was a link.
        let write = || -> io::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
            file.write_all(hash.as_bytes())?;
            file.persist(&self.path)?;
            Ok(())
        };
        write().with_context(|| format!("failed to write `{}`", self.path.display()))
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
                outputs: StoredOutputs::Directory(unit.out_dir.clone()),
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
            dedup: files.shared_storage().and_then(|storage| {
                StoredOutputs::for_unit(build_runner, unit)
                    .map(|outputs| UnitOutputDedup { outputs, storage })
            }),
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
    outputs: StoredOutputs,
    storage: Arc<SharedStorage>,
}

#[derive(Debug)]
enum StoredOutputs {
    Directory(PathBuf),
    RustdocJson(PathBuf),
}

impl StoredOutputs {
    // Keep this in sync with CompilationFiles::output_dir and prepare_rustdoc.
    // Ineligible modes may still have a reference from an earlier Cargo.
    fn for_unit(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        if unit.mode.is_doc_scrape() || unit.mode.is_doc_test() || unit.artifact.is_true() {
            // Scrapes also write to doc/, and artifact dependencies write outside out/.
            return None;
        }
        let out = runner.files().out_dir(unit);
        if unit.mode.is_doc() {
            // HTML includes shared files under doc/. Only JSON has a single
            // owned file, even when the package has several document targets.
            return runner
                .bcx
                .build_config
                .intent
                .wants_doc_json_output()
                .then(|| {
                    Self::RustdocJson(out.join(format!("{}.json", unit.target.crate_name())))
                });
        }
        // Rustc clears the output directory before each invocation. This
        // includes host build script executables, but never script runs.
        Some(Self::Directory(out))
    }

    fn matches(&self, entry: &crate::compiler::shared_storage::UnitOutputEntry) -> bool {
        match self {
            Self::Directory(_) => true,
            Self::RustdocJson(path) => {
                entry.objects.len() == 1
                    && entry
                        .objects
                        .contains_key(std::path::Path::new(path.file_name().unwrap()))
            }
        }
    }

    fn store(&self, storage: &SharedStorage) -> CargoResult<String> {
        match self {
            Self::Directory(path) => storage.insert_or_dedup_out_dir(path),
            Self::RustdocJson(path) => storage.insert_output_file(path),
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
        let UnitOutputDedup { outputs, storage } = self.dedup;
        let output_hash = match outputs.store(&storage) {
            Ok(output_hash) => output_hash,
            Err(err) => {
                debug!(?outputs, ?err, "failed to insert file into object storage");
                return Ok(UnitStoragePublicationOutcome::DeduplicationFailed);
            }
        };
        self.reference.write(&output_hash)?;
        Ok(UnitStoragePublicationOutcome::Published { hash: output_hash })
    }

    /// Produce a candidate for the job's terminal message. The scheduler
    /// decides which successful publication represents the final directory.
    pub(in crate::compiler) fn store(self) -> CargoResult<Option<String>> {
        match self.publish()? {
            UnitStoragePublicationOutcome::Published { hash } => Ok(Some(hash)),
            UnitStoragePublicationOutcome::DeduplicationFailed => Ok(None),
        }
    }
}

/// Whether the output directory of a unit can be stored in shared storage,
/// by this build or an earlier one.
pub(in crate::compiler) fn may_have_storage_output(unit: &Unit) -> bool {
    // Local units change frequently and leave behind objects unlikely to be reused.
    !unit.is_local()
        // Build scripts can edit files left in OUT_DIR by a previous run.
        // With hard links, those edits would also change the stored files.
        && !unit.mode.is_run_custom_build()
}

/// Candidate for a single output directory. An existing object needs
/// no publisher. An absent reference can only be repaired under exclusion.
#[derive(Default)]
pub(in crate::compiler) struct FreshStorage {
    pub(in crate::compiler) hash: Option<String>,
    pub(in crate::compiler) repair: Option<UnitStoragePublisher>,
}

pub(in crate::compiler) fn prepare_fresh_storage(
    build_runner: &BuildRunner<'_, '_>,
    unit: &Unit,
) -> CargoResult<FreshStorage> {
    if !may_have_storage_output(unit) {
        return Ok(FreshStorage::default());
    }
    let Some(storage) = build_runner.files().shared_storage() else {
        return Ok(FreshStorage::default());
    };
    let Some(outputs) = StoredOutputs::for_unit(build_runner, unit) else {
        return Ok(FreshStorage::default());
    };
    let read = UnitRead::require(build_runner, unit);
    let reference = UnitOutputReference::new(read.output_hash());
    debug!(
        "checking unit output reference {}",
        reference.path.display()
    );

    // Garbage collection may have removed the object since the last build.
    if let Lookup::Verified(hash) = reference.read()?
        && let Lookup::Verified(entry) = storage.verify_unit_output(hash)?
        && outputs.matches(&entry)
    {
        return Ok(FreshStorage {
            hash: Some(hash.to_string()),
            repair: None,
        });
    }

    let policy = match build_runner.files().layout(unit.kind).build_dir().access() {
        BuildDirAccess::Exclusive { .. } => FreshStoragePolicy::AllowRepair,
        BuildDirAccess::Shared { .. } | BuildDirAccess::Skipped { .. } => {
            FreshStoragePolicy::RegisterOnly
        }
    };
    let repair = UnitStoragePublisher::for_fresh_miss(policy, reference, || UnitOutputDedup {
        outputs,
        storage,
    });
    Ok(FreshStorage { hash: None, repair })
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
    fn bounded_output_reference() {
        let root = tempfile::tempdir().unwrap();
        let reference = UnitOutputReference::new(root.path().join("output-hash"));
        assert!(matches!(reference.read().unwrap(), Lookup::Missing));
        for bytes in [
            vec![b'0'; 63],
            vec![b'0'; 65],
            vec![b'/'; 64],
            vec![0xff; 64],
        ] {
            fs::write(&reference.path, bytes).unwrap();
            assert!(matches!(reference.read().unwrap(), Lookup::Invalid));
        }
        let digest = blake3::hash(b"data");
        fs::write(&reference.path, digest.to_string().to_uppercase()).unwrap();
        assert!(matches!(reference.read().unwrap(), Lookup::Verified(hash) if hash == digest));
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
                        outputs: StoredOutputs::Directory(unit.out_dir.clone()),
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

        assert!(matches!(reference.read().unwrap(), Lookup::Missing));
        let publisher = for_fresh_miss(FreshStoragePolicy::AllowRepair).unwrap();
        let UnitStoragePublicationOutcome::Published { hash } = publisher.publish().unwrap() else {
            panic!("publication failed");
        };
        assert!(
            matches!(reference.read().unwrap(), Lookup::Verified(digest) if digest.to_string() == hash)
        );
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
                outputs: StoredOutputs::Directory(unit.out_dir.clone()),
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
