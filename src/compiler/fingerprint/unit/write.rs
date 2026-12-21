//! Rebuilding dirty units under directory or per-unit locking.
//!
//! Under the build directory lock, preparation invalidates the fingerprint
//! immediately. With per-unit locking, other builds may still be reading
//! the unit. The scheduler holds the pending [`UnitMutation`] until it
//! reserves write access for the job.
//!
//! Invalidation precedes any changes to the outputs. The job removes stale
//! files, runs the build, and publishes the new fingerprint last.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;

use super::super::{DirtyReason, Fingerprint, UnitFingerprintUpdate, write_fingerprint};
use super::UnitPreparation;
use super::storage::{UnitStorageMutation, UnitStoragePublisher};
#[cfg(test)]
use super::test_support::{TestUnit, TestUnitOutputs};
use crate::compiler::job_queue::JobState;
use crate::compiler::locking::{Attempt, Identity, WriteReservation};
use crate::compiler::{BuildRunner, Unit, Work, remove_stale_file};
#[cfg(test)]
use crate::compiler::{Job, UnitIndex};
use crate::util::errors::CargoResult;

/// A unit that needs rebuilding and the state required to replace its files.
#[must_use]
pub(in crate::compiler) struct DirtyUnit {
    reason: DirtyReason,
    phase: WritePhase,
}

enum WritePhase {
    /// The unit is invalidated and its job may run.
    Invalidated { unit: InvalidatedUnit },
    /// Invalidation requires a matching write reservation from the scheduler.
    AwaitingLock {
        identity: Identity,
        mutation: UnitMutation,
    },
}

impl DirtyUnit {
    pub(in crate::compiler) fn admit(
        self,
        reservation: Option<WriteReservation>,
    ) -> CargoResult<InvalidatedUnit> {
        match (self.phase, reservation) {
            (WritePhase::Invalidated { unit }, None) => Ok(unit),
            (WritePhase::AwaitingLock { identity, mutation }, Some(reservation)) => {
                let attempt = reservation.check(identity)?;
                UnitWriteClaim { mutation }.invalidate(Some(attempt))
            }
            _ => anyhow::bail!("missing or unexpected unit write reservation"),
        }
    }

    /// Prepares to replace the unit's files, invalidating the fingerprint
    /// immediately if the build holds the directory lock.
    pub(in crate::compiler::fingerprint) fn prepare(
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        preparation: UnitPreparation<'_>,
        reason: DirtyReason,
        fingerprint_publisher: UnitFingerprintPublisher,
    ) -> CargoResult<Self> {
        let output_mutation = match preparation {
            UnitPreparation::Compilation {
                message_cache_path, ..
            } => Some(UnitOutputMutation::new(
                build_runner,
                unit,
                message_cache_path,
            )),
            // Build script runs keep their outputs and cache no diagnostics.
            UnitPreparation::BuildScriptRun => None,
        };
        let mutation = UnitMutation {
            fingerprint_publisher,
            output_mutation,
        };
        let index = build_runner.bcx.unit_to_index[unit];
        let phase = mutation.prepare(build_runner.locks.identity(index))?;
        Ok(Self { reason, phase })
    }

    pub(in crate::compiler) fn reason(&self) -> &DirtyReason {
        &self.reason
    }
}

/// Everything that a dirty unit changes on disk, from invalidating its
/// previous build to publishing its new fingerprint.
struct UnitMutation {
    fingerprint_publisher: UnitFingerprintPublisher,
    output_mutation: Option<UnitOutputMutation>,
}

impl UnitMutation {
    fn prepare(self, identity: Option<Identity>) -> CargoResult<WritePhase> {
        match identity {
            None => Ok(WritePhase::Invalidated {
                unit: UnitWriteClaim { mutation: self }.invalidate(None)?,
            }),
            Some(identity) => Ok(WritePhase::AwaitingLock {
                identity,
                mutation: self,
            }),
        }
    }
}

/// Linking or announcing compiler outputs must wait until the command
/// has finished reading its inputs under protection.
#[must_use]
pub(in crate::compiler) struct BuildWork {
    pub(in crate::compiler) command: Work,
    pub(in crate::compiler) link_targets: Option<Work>,
}

impl BuildWork {
    pub(in crate::compiler) fn command_only(command: Work) -> Self {
        Self {
            command,
            link_targets: None,
        }
    }
}

/// Permission to invalidate a unit under the build directory or unit lock policy.
///
/// The caller retains any lock. Dropping an unused claim changes no files.
#[must_use]
struct UnitWriteClaim {
    mutation: UnitMutation,
}

impl UnitWriteClaim {
    /// Invalidates the previous fingerprint of the unit.
    ///
    /// No file of the previous build is changed before this succeeds.
    fn invalidate(self, attempt: Option<Arc<Attempt>>) -> CargoResult<InvalidatedUnit> {
        let UnitMutation {
            fingerprint_publisher,
            output_mutation,
        } = self.mutation;
        // An interrupted build can leave incomplete outputs newer than
        // their inputs. Invalidate the current hash even if planning saw
        // none, since another build may have published one meanwhile.
        // An empty file lets the next build explain why the unit is dirty.
        let path = &fingerprint_publisher.hash_path;
        match OpenOptions::new().write(true).truncate(true).open(path) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("failed to write `{}`", path.display()));
            }
        }
        Ok(InvalidatedUnit {
            attempt,
            fingerprint_publisher,
            output_mutation,
        })
    }
}

/// A unit whose previous fingerprint has been invalidated, so that its files
/// may be replaced.
#[must_use]
pub(in crate::compiler) struct InvalidatedUnit {
    attempt: Option<Arc<Attempt>>,
    fingerprint_publisher: UnitFingerprintPublisher,
    output_mutation: Option<UnitOutputMutation>,
}

impl InvalidatedUnit {
    /// Removes the stale files of the unit, runs `body`, and then publishes
    /// the new outputs and fingerprint.
    pub(in crate::compiler) fn run(
        self,
        state: &JobState<'_, '_>,
        body: BuildWork,
    ) -> CargoResult<Option<String>> {
        let storage_publisher = match self.output_mutation {
            Some(output_mutation) => output_mutation.remove()?,
            None => None,
        };

        body.command.call(state)?;
        if let Some(attempt) = self.attempt {
            attempt.check_inputs()?;
        }
        if let Some(link_targets) = body.link_targets {
            link_targets.call(state)?;
        }
        let hash = match storage_publisher {
            Some(publisher) => publisher.store()?,
            None => None,
        };
        self.fingerprint_publisher.publish()?;
        if let Some(publication) = state.cache_publication.take() {
            if let Some(report) = &state.measurement {
                report.entry.set(Some(publication.entry()));
            }
            let status = publication.publish(state.measurement.as_deref());
            if let Some(report) = &state.measurement {
                report.publication.set(Some(status));
            }
        }
        Ok(hash)
    }
}

/// Writes the new fingerprint of a dirty unit once the unit has been rebuilt.
#[must_use]
pub(in crate::compiler::fingerprint) struct UnitFingerprintPublisher {
    /// The short fingerprint hash file, which is invalidated before the unit
    /// is rebuilt.
    hash_path: PathBuf,
    fingerprint: Arc<Fingerprint>,
    /// Adjusts the fingerprint once the unit has run, before it is written.
    update: Option<UnitFingerprintUpdate>,
}

impl UnitFingerprintPublisher {
    pub(in crate::compiler::fingerprint) fn new(
        hash_path: PathBuf,
        fingerprint: Arc<Fingerprint>,
        update: Option<UnitFingerprintUpdate>,
    ) -> Self {
        Self {
            hash_path,
            fingerprint,
            update,
        }
    }

    fn publish(self) -> CargoResult<()> {
        if let Some(update) = self.update {
            update(&self.fingerprint)?;
        }
        write_fingerprint(&self.hash_path, &self.fingerprint)
    }
}

/// The files of a previous build that a dirty compiler or rustdoc unit
/// removes before it runs.
struct UnitOutputMutation {
    /// The cached diagnostics of the previous build.
    ///
    /// The new build creates this file only if it emits any messages, so
    /// the old one must be removed even if the new build never writes one.
    message_cache_path: PathBuf,
    storage_mutation: Option<UnitStorageMutation>,
}

impl UnitOutputMutation {
    fn new(build_runner: &BuildRunner<'_, '_>, unit: &Unit, message_cache_path: &Path) -> Self {
        Self {
            message_cache_path: message_cache_path.to_path_buf(),
            storage_mutation: UnitStorageMutation::for_unit(build_runner, unit),
        }
    }

    /// Removes stale outputs and returns the publisher for any replacements
    /// that will be stored in shared storage.
    fn remove(self) -> CargoResult<Option<UnitStoragePublisher>> {
        remove_stale_file(&self.message_cache_path)?;
        match self.storage_mutation {
            Some(storage) => storage.remove(),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
impl TestUnit {
    /// Creates a dirty job under directory locking.
    pub(in crate::compiler) fn dirty_job(
        &self,
        outputs: TestUnitOutputs,
        body: Work,
    ) -> CargoResult<Job> {
        let mutation = UnitMutation::for_test(self, outputs);
        let dirty = DirtyUnit {
            reason: DirtyReason::FreshBuild,
            phase: mutation.prepare(None)?,
        };
        Ok(Job::build(dirty, BuildWork::command_only(body)))
    }

    fn invalidate(&self, outputs: TestUnitOutputs) -> InvalidatedUnit {
        let mutation = UnitMutation::for_test(self, outputs);
        match mutation.prepare(None).unwrap() {
            WritePhase::Invalidated { unit } => unit,
            WritePhase::AwaitingLock { .. } => panic!("directory locking awaits a lock"),
        }
    }
}

#[cfg(test)]
impl UnitMutation {
    fn for_test(unit: &TestUnit, outputs: TestUnitOutputs) -> Self {
        Self::for_test_with_update(unit, outputs, None)
    }

    fn for_test_with_update(
        unit: &TestUnit,
        outputs: TestUnitOutputs,
        update: Option<UnitFingerprintUpdate>,
    ) -> Self {
        let output_mutation = match outputs {
            TestUnitOutputs::BuildScriptRun => None,
            outputs => Some(UnitOutputMutation {
                message_cache_path: unit.message_cache_path.clone(),
                storage_mutation: UnitStorageMutation::for_test(unit, outputs),
            }),
        };
        let fingerprint = Arc::new(Fingerprint {
            rustc: 1,
            ..Fingerprint::new()
        });
        Self {
            fingerprint_publisher: UnitFingerprintPublisher::new(
                unit.hash_path.clone(),
                fingerprint,
                update,
            ),
            output_mutation,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::test_support::storage;
    use super::*;
    use crate::compiler::fingerprint::LocalFingerprint;
    use crate::util;

    #[test]
    fn directory_locking_invalidates_without_removing() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        unit.seed_previous_build();

        let invalidated = unit.invalidate(TestUnitOutputs::Stored(storage(dir.path())));
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap(), "");
        assert!(unit.message_cache_path.exists());
        assert!(unit.output_hash_path.exists());

        drop(invalidated);
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap(), "");
        assert!(unit.message_cache_path.exists());
        assert!(unit.output_hash_path.exists());
    }

    #[test]
    fn failed_admission_preserves_existing_files() {
        use crate::compiler::inspection::{LockKey, UnitKeys};
        use crate::compiler::job_queue::JobId;
        use crate::compiler::locking::{Admission, GuardBudget, UnitLocks};
        use crate::util::flock::UnitAccess;

        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        unit.seed_previous_build();
        let first = UnitIndex(0);
        let second = UnitIndex(1);
        let path = dir.path().join(".lock");
        let keys = UnitKeys::from_paths([path.clone(), path].into_iter());
        let mut locks = UnitLocks::default();
        assert!(
            locks
                .inspect(keys, GuardBudget::Unlimited)
                .unwrap()
                .is_none()
        );
        let pending = UnitMutation::for_test(&unit, TestUnitOutputs::Unstored)
            .prepare(locks.identity(first))
            .unwrap();
        locks.release(LockKey(0));
        let id = JobId(1);
        let Admission::Ready(reservation) = locks.admit(second, id, UnitAccess::Write).unwrap()
        else {
            panic!("expected a reservation for the sibling")
        };
        let dirty = DirtyUnit {
            phase: pending,
            reason: DirtyReason::FreshBuild,
        };
        let error = dirty.admit(reservation).err().unwrap();
        locks
            .settle(second, id, &mut Err(error), &mut Default::default())
            .unwrap();
        assert!(!locks.holds_writer());
        assert_eq!(
            fs::read_to_string(unit.hash_path).unwrap(),
            "0123456789abcdef"
        );
        assert_eq!(
            fs::read_to_string(unit.message_cache_path).unwrap(),
            "old diagnostics"
        );
        assert_eq!(
            fs::read_to_string(unit.output_hash_path).unwrap(),
            "old reference"
        );
    }

    #[test]
    fn failed_fingerprint_update_skips_writes() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        let json_path = unit.hash_path.with_extension("json");
        fs::write(&unit.hash_path, "").unwrap();
        fs::write(&json_path, "{\"old\": true}").unwrap();

        let update: UnitFingerprintUpdate =
            Box::new(|_| Err(anyhow::format_err!("distinctive update failure")));
        let mutation = UnitMutation::for_test_with_update(
            &unit,
            TestUnitOutputs::BuildScriptRun,
            Some(update),
        );
        let err = mutation.fingerprint_publisher.publish().err().unwrap();
        assert_eq!(err.to_string(), "distinctive update failure");
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap(), "");
        assert_eq!(fs::read_to_string(&json_path).unwrap(), "{\"old\": true}");
    }

    #[test]
    fn failed_invalidation_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        unit.seed_previous_build();
        fs::remove_file(&unit.hash_path).unwrap();
        fs::create_dir(&unit.hash_path).unwrap();

        let mutation = UnitMutation::for_test(&unit, TestUnitOutputs::Stored(storage(dir.path())));
        let err = mutation
            .prepare(None)
            .err()
            .expect("invalidating a directory must fail");
        assert_eq!(
            err.to_string(),
            format!("failed to write `{}`", unit.hash_path.display())
        );
        assert!(unit.message_cache_path.exists());
        assert!(unit.output_hash_path.exists());
    }

    #[test]
    fn fingerprint_update_applies_before_write() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());

        let update: UnitFingerprintUpdate = Box::new(|fingerprint| {
            *fingerprint.local.lock().unwrap() =
                vec![LocalFingerprint::Precalculated("updated".to_string())];
            Ok(())
        });
        let mutation = UnitMutation::for_test_with_update(
            &unit,
            TestUnitOutputs::BuildScriptRun,
            Some(update),
        );
        let fingerprint = Arc::clone(&mutation.fingerprint_publisher.fingerprint);
        mutation.fingerprint_publisher.publish().unwrap();

        let json = fs::read_to_string(unit.hash_path.with_extension("json")).unwrap();
        assert!(json.contains("updated"));
        assert_eq!(
            fs::read_to_string(&unit.hash_path).unwrap(),
            util::to_hex(util::hash_u64(&*fingerprint))
        );
    }

    #[test]
    fn invalidation_after_first_publication() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        let mutation = UnitMutation::for_test(&unit, TestUnitOutputs::Diagnostics);
        assert!(!unit.hash_path.exists());

        // Another build publishes between preparation and admission.
        fs::write(&unit.hash_path, "1234567890abcdef").unwrap();
        let _ = UnitWriteClaim { mutation }.invalidate(None).unwrap();
        assert!(fs::read(&unit.hash_path).unwrap().is_empty());
    }

    #[test]
    fn invalidation_without_previous_build() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());

        let invalidated = unit.invalidate(TestUnitOutputs::Diagnostics);
        assert!(!unit.hash_path.exists());
        let publisher = invalidated.output_mutation.unwrap().remove().unwrap();
        assert!(publisher.is_none());
    }

    #[test]
    fn removal_depends_on_unit_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());

        unit.seed_previous_build();
        let invalidated = unit.invalidate(TestUnitOutputs::BuildScriptRun);
        assert!(invalidated.output_mutation.is_none());

        let invalidated = unit.invalidate(TestUnitOutputs::Diagnostics);
        let publisher = invalidated.output_mutation.unwrap().remove().unwrap();
        assert!(publisher.is_none());
        assert!(!unit.message_cache_path.exists());
        assert!(unit.output_hash_path.exists());

        // A reference from an earlier build is removed even without storage.
        unit.seed_previous_build();
        let invalidated = unit.invalidate(TestUnitOutputs::Unstored);
        let publisher = invalidated.output_mutation.unwrap().remove().unwrap();
        assert!(publisher.is_none());
        assert!(!unit.message_cache_path.exists());
        assert!(!unit.output_hash_path.exists());

        unit.seed_previous_build();
        let invalidated = unit.invalidate(TestUnitOutputs::Stored(storage(dir.path())));
        let publisher = invalidated.output_mutation.unwrap().remove().unwrap();
        assert!(publisher.is_some());
        assert!(!unit.message_cache_path.exists());
        assert!(!unit.output_hash_path.exists());

        // Dropping the publisher stores nothing.
        drop(publisher);
        assert!(!unit.output_hash_path.exists());
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap(), "");
    }

    #[test]
    fn removal_stops_at_first_failure() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        let storage = storage(dir.path());

        unit.seed_previous_build();
        fs::remove_file(&unit.message_cache_path).unwrap();
        fs::create_dir(&unit.message_cache_path).unwrap();
        let invalidated = unit.invalidate(TestUnitOutputs::Stored(Arc::clone(&storage)));
        let err = invalidated.output_mutation.unwrap().remove().err().unwrap();
        assert_eq!(
            err.to_string(),
            format!(
                "failed to remove file `{}`",
                unit.message_cache_path.display()
            )
        );
        assert!(unit.output_hash_path.exists());
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap(), "");
        fs::remove_dir(&unit.message_cache_path).unwrap();

        unit.seed_previous_build();
        fs::remove_file(&unit.output_hash_path).unwrap();
        fs::create_dir(&unit.output_hash_path).unwrap();
        let invalidated = unit.invalidate(TestUnitOutputs::Stored(storage));
        let err = invalidated.output_mutation.unwrap().remove().err().unwrap();
        assert_eq!(
            err.to_string(),
            format!(
                "failed to remove file `{}`",
                unit.output_hash_path.display()
            )
        );
        assert!(!unit.message_cache_path.exists());
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap(), "");
    }
}
