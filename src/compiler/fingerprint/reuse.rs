//! Recheck a provisional unit while its files and finished inputs are
//! protected. A failed check leaves the pending build and its mutation intact.

use cargo_util::collections::HashMap;
use cargo_util::paths;
use tracing::debug;

use super::publication::{Evidence, Marker, Observation};
use super::{
    Fingerprint, FingerprintInputs, FsStatus, RebuildPolicy, UnitObservation, build_root,
    script_inputs,
};
use crate::CargoResult;
use crate::compiler::custom_build;
use crate::compiler::inspection::UnitRead;
use crate::compiler::locking::{AdmissionProbe, InputAccess, SharedProbe, UnitLocks};
use crate::compiler::{BuildRunner, Job, Unit, UnitIndex};
use crate::util;
use crate::util::flock::UnitAccess;

#[derive(Default)]
pub(in crate::compiler) struct Reuse {
    pending: HashMap<UnitIndex, Plan>,
    finished: HashMap<UnitIndex, FinishedInput>,
}

enum FinishedInput {
    Local(FsStatus),
    Reused(FsStatus),
}

impl FinishedInput {
    fn status(&self) -> &FsStatus {
        match self {
            Self::Local(status) | Self::Reused(status) => status,
        }
    }
}

struct Candidate {
    marker: Marker,
    change: Change,
}

enum Plan {
    Command,
    Candidate(Evidence),
    Accepted(Candidate),
}

#[derive(Clone, Copy)]
enum Change {
    Unchanged,
    PossibleReplacement,
}

impl Reuse {
    /// Check a protected publication against the observations made so far.
    /// Only a candidate with evidence of the required ordering merits a
    /// full fingerprint and filesystem check.
    fn candidate(
        runner: &mut BuildRunner<'_, '_>,
        unit: &Unit,
        access: UnitAccess,
    ) -> Option<Candidate> {
        let index = runner.bcx.unit_to_index[unit];
        let Some(Plan::Candidate(evidence)) = runner.reuse.pending.get(&index) else {
            return None;
        };
        let fingerprint = &runner.fingerprints[unit];
        if runner.reuse.input_access(&runner.locks, fingerprint) != InputAccess::Ready
            || !runner.locks.holds_guard(index)
        {
            return None;
        }
        let observed = Observation::read(&UnitRead::require(runner, unit));
        let candidate = match observed {
            Observation::Present(marker) if evidence.covers(marker) => {
                let change = if evidence.may_have_changed(marker) {
                    Change::PossibleReplacement
                } else {
                    Change::Unchanged
                };
                Some(Candidate { marker, change })
            }
            _ => None,
        };
        // After a miss, these inputs remain protected. A transition
        // from this observation can establish ordering even on tied clocks.
        // An unchanged marker cannot trigger another full scan each tick.
        if access == UnitAccess::Read {
            let Some(Plan::Candidate(evidence)) = runner.reuse.pending.get_mut(&index) else {
                unreachable!()
            };
            evidence.observed(observed);
        }
        candidate
    }

    /// Sample pending consumers while the new input is still exclusive.
    /// Even a future-dated consumer visible now predates the replacement.
    /// A busy consumer needs strict ordering and an actual handoff.
    pub(in crate::compiler) fn complete(
        runner: &mut BuildRunner<'_, '_>,
        unit: &Unit,
        units: &HashMap<UnitIndex, Unit>,
    ) -> CargoResult<()> {
        if runner.reuse.pending.is_empty() {
            return Ok(());
        }
        let index = runner.bcx.unit_to_index[unit];
        let Some(plan) = runner.reuse.pending.remove(&index) else {
            return Ok(());
        };
        if runner.locks.consumers(index).is_empty() || !runner.locks.holds_guard(index) {
            return Ok(());
        }
        let fingerprint = &runner.fingerprints[unit];
        // An override supplies only configuration, which is already part
        // of the hash. No new file or invocation time can invalidate a
        // consumer that still matches that configuration.
        if unit.mode.is_run_custom_build() && fingerprint.outputs.is_empty() {
            runner.reuse.finished.insert(
                index,
                FinishedInput::Reused(FsStatus::UpToDate { mtime: None }),
            );
            return Ok(());
        }
        let start = if let Plan::Accepted(candidate) = &plan {
            candidate.marker.start
        } else if runner.locks.can_share(index) {
            paths::mtime(&runner.files().timestamp_file(unit)).ok()
        } else {
            // No peer can have used a result that has never left our
            // exclusive control. Skip both sampling and revalidation.
            for consumer in runner.locks.consumers(index) {
                if let Some(plan @ Plan::Candidate(_)) = runner.reuse.pending.get_mut(consumer) {
                    *plan = Plan::Command;
                }
            }
            return Ok(());
        };
        let status = if fingerprint.outputs.is_empty() {
            FsStatus::UpToDate { mtime: None }
        } else if start.is_some() {
            FsStatus::UpToDate { mtime: start }
        } else {
            FsStatus::Stale
        };
        let local = match plan {
            Plan::Accepted(candidate) => {
                runner
                    .reuse
                    .finished
                    .insert(index, FinishedInput::Reused(status));
                if let Change::Unchanged = candidate.change {
                    return Ok(());
                }
                false
            }
            Plan::Command | Plan::Candidate(_) => {
                runner
                    .reuse
                    .finished
                    .insert(index, FinishedInput::Local(status));
                true
            }
        };
        for consumer in runner.locks.consumers(index).to_vec() {
            if !matches!(
                runner.reuse.pending.get(&consumer),
                Some(Plan::Candidate(_))
            ) {
                continue;
            }
            let observation = if local
                && let SharedProbe::Ready(reader) = runner.locks.borrow_reader(consumer)?
            {
                let read = UnitRead::require(runner, &units[&consumer]);
                let observation = Observation::read(&read);
                runner.locks.return_reader(consumer, reader);
                observation
            } else {
                Observation::Unavailable
            };
            if let Some(Plan::Candidate(evidence)) = runner.reuse.pending.get_mut(&consumer) {
                evidence.replaced(start);
                evidence.observed(observation);
            }
        }
        Ok(())
    }

    fn input_access(&self, locks: &UnitLocks, fingerprint: &Fingerprint) -> InputAccess {
        let mut access = InputAccess::Ready;
        for dep in &fingerprint.deps {
            let input = dep.fingerprint.index;
            // Preserve pipelining. An unfinished producer cannot validate
            // an old result, but its metadata may already allow a command.
            if self.pending.contains_key(&input) {
                return InputAccess::Unavailable;
            }
            // A sibling may still need this writer, or the conversion
            // may have retained it. No peer has seen our output yet.
            if matches!(self.finished.get(&input), Some(FinishedInput::Local(_)))
                && !locks.is_shared(input)
            {
                return InputAccess::Unavailable;
            }
            match locks.input_access(fingerprint.index, input) {
                InputAccess::Ready => {}
                InputAccess::Unavailable => return InputAccess::Unavailable,
                blocked @ InputAccess::Local(_) => access = blocked,
            }
        }
        access
    }

    pub(in crate::compiler) fn is_candidate(&self, index: UnitIndex) -> bool {
        matches!(self.pending.get(&index), Some(Plan::Candidate(_)))
    }

    /// Keep only the marker and invocation time of a released observation.
    /// A forced command remains mandatory regardless of its dirty reason.
    pub(in crate::compiler) fn plan(
        &mut self,
        index: UnitIndex,
        locks: &UnitLocks,
        policy: RebuildPolicy,
        observation: &UnitObservation,
    ) {
        let plan = match policy {
            RebuildPolicy::Always => Plan::Command,
            RebuildPolicy::IfStale => {
                let mut evidence = Evidence::new(observation.publication);
                // A protected, known-stale publication cannot become a
                // hit by waiting. A deferred check never made that claim.
                if observation.dirty_reason.is_some() && !locks.is_deferred(index) {
                    evidence.observed(observation.publication);
                }
                Plan::Candidate(evidence)
            }
        };
        self.pending.insert(index, plan);
    }

    pub(in crate::compiler) fn try_reuse(
        runner: &mut BuildRunner<'_, '_>,
        unit: &Unit,
        access: UnitAccess,
    ) -> CargoResult<Option<Job>> {
        let index = runner.bcx.unit_to_index[unit];
        let candidate = Self::candidate(runner, unit, access);
        let fingerprint = &runner.fingerprints[unit];
        let script = if unit.mode.is_run_custom_build() {
            if candidate.is_none() && access == UnitAccess::Read {
                return Ok(None);
            }
            // Read the directives once under this guard. A writer also
            // needs them for its pre-run local inputs on a miss.
            let snapshot = custom_build::snapshot(runner, unit).expect("protected script");
            let local = script_inputs(runner, unit, &snapshot.deps)?;
            let valid = match &candidate {
                Some(candidate)
                    if !matches!(
                        snapshot.previous,
                        custom_build::PreviousRun::Observed(Err(_))
                    ) =>
                {
                    runner.reuse.valid(runner, unit, candidate.marker, &local)?
                }
                _ => false,
            };
            if valid || access == UnitAccess::Write {
                *fingerprint.local.lock().unwrap() = local;
                fingerprint.clear_memoized();
            }
            if !valid {
                return Ok(None);
            }
            Some(snapshot)
        } else {
            let Some(candidate) = &candidate else {
                return Ok(None);
            };
            // The marker lives in the build directory, but rustdoc
            // writes HTML (including scraped sources) to the target
            // directory. A peer sharing our marker may have written
            // its HTML elsewhere. Only an unchanged observation can
            // be revalidated here. JSON is linked from the unit itself.
            if matches!(candidate.change, Change::PossibleReplacement)
                && (unit.mode.is_doc() || unit.mode.is_doc_scrape())
                && !runner.bcx.build_config.intent.wants_doc_json_output()
            {
                return Ok(None);
            }
            if !runner.reuse.valid(
                runner,
                unit,
                candidate.marker,
                &fingerprint.local.lock().unwrap(),
            )? {
                return Ok(None);
            }
            None
        };
        let candidate = candidate.expect("validated publication");
        debug!("reusing concurrent output for {unit:?}");
        let work = match script {
            Some(snapshot) => custom_build::replay(runner, unit, snapshot.previous)
                .expect("a protected script has a previous run observation"),
            None => crate::compiler::replay(runner, unit, runner.files().message_cache_path(unit))?,
        };
        runner
            .reuse
            .pending
            .insert(index, Plan::Accepted(candidate));
        if runner.bcx.gctx.cli_unstable().mtime_on_use {
            super::touch_fingerprint(&runner.files().fingerprint_file_path(unit, ""));
        }
        Ok(Some(Job::reuse(runner, index, work, None)))
    }

    /// Reuse is also possible while peers are reading an output. A
    /// group containing more potential writers must retain an exclusive
    /// guard between siblings. Never upgrade an accepted reader.
    pub(in crate::compiler) fn try_shared(
        runner: &mut BuildRunner<'_, '_>,
        unit: &Unit,
        probe: AdmissionProbe,
    ) -> CargoResult<SharedProbe<Option<Job>>> {
        if probe == AdmissionProbe::WriteOnly {
            return Ok(SharedProbe::Unavailable);
        }
        let index = runner.bcx.unit_to_index[unit];
        let Some(Plan::Candidate(evidence)) = runner.reuse.pending.get(&index) else {
            return Ok(SharedProbe::Unavailable);
        };
        // A known-stale result normally needs a writer. Avoid probing
        // twice on an uncontended rebuild. After contention, try to keep
        // a reader so that other builds can reuse the same publication.
        if probe == AdmissionProbe::Initial && evidence.has_baseline() {
            return Ok(SharedProbe::Unavailable);
        }
        match runner
            .reuse
            .input_access(&runner.locks, &runner.fingerprints[unit])
        {
            InputAccess::Local(owner) => return Ok(SharedProbe::Local(owner)),
            InputAccess::Unavailable => return Ok(SharedProbe::Unavailable),
            InputAccess::Ready => {}
        }
        let keys = runner.locks.keys().unwrap();
        if keys.members(keys.key(index)).len() != 1 {
            return Ok(SharedProbe::Unavailable);
        }
        let reader = match runner.locks.borrow_reader(index)? {
            SharedProbe::Ready(reader) => reader,
            SharedProbe::Local(owner) => return Ok(SharedProbe::Local(owner)),
            SharedProbe::External => return Ok(SharedProbe::External),
            SharedProbe::Unavailable => return Ok(SharedProbe::Unavailable),
        };
        let result = Self::try_reuse(runner, unit, UnitAccess::Read);
        if !matches!(result, Ok(Some(_))) {
            runner.locks.return_reader(index, reader);
        }
        // A shared miss may become a hit if a peer publishes while
        // this job waits for a worker. An ineligible job needs no timer.
        result.map(SharedProbe::Ready)
    }

    fn valid(
        &self,
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        marker: Marker,
        local: &[super::LocalFingerprint],
    ) -> CargoResult<bool> {
        let fingerprint = &runner.fingerprints[unit];
        let hash = util::hash_u64(FingerprintInputs { fingerprint, local });
        if marker.hash != hash {
            return Ok(false);
        }
        let bcx = runner.bcx;
        // Never consult the planning caches after dropping their guards.
        let status = fingerprint.evaluate_filesystem(
            local,
            |dep| {
                self.finished
                    .get(&dep.index)
                    .map_or(&dep.fs_status, FinishedInput::status)
            },
            &mut HashMap::default(),
            &mut HashMap::default(),
            &unit.pkg,
            &build_root(runner),
            bcx.ws.root(),
            bcx.gctx.cargo_exe()?,
            bcx.gctx,
            &runner.files().timestamp_file(unit),
        )?;
        Ok(status.up_to_date())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::fingerprint::DirtyReason;

    #[test]
    fn inputs_must_be_finished_and_available_for_validation() {
        use crate::compiler::inspection::UnitKeys;
        use crate::compiler::job_queue::JobId;
        use crate::compiler::locking::{Admission, GuardBudget};

        let dir = tempfile::tempdir().unwrap();
        if !crate::util::flock::test_support::locking_supported(dir.path()) {
            return;
        }
        let input = UnitIndex(0);
        let sibling = UnitIndex(1);
        let mut consumer = Fingerprint::new();
        consumer.index = UnitIndex(2);
        let dependency = |index| super::super::DepFingerprint {
            pkg_id: 0,
            name: "input".into(),
            public: false,
            fingerprint: Fingerprint {
                index,
                ..Fingerprint::new()
            }
            .into(),
        };
        consumer.deps.push(dependency(input));
        let path = dir.path().join("shared");
        let keys =
            UnitKeys::from_paths([path.clone(), path, dir.path().join("consumer")].into_iter());
        let mut locks = UnitLocks::default();
        assert!(
            locks
                .inspect(keys, GuardBudget::Unlimited)
                .unwrap()
                .is_none()
        );
        let mut reuse = Reuse::default();
        assert_eq!(reuse.input_access(&locks, &consumer), InputAccess::Ready);

        reuse.pending.insert(input, Plan::Command);
        assert_eq!(
            reuse.input_access(&locks, &consumer),
            InputAccess::Unavailable
        );
        reuse.pending.remove(&input);
        assert_eq!(reuse.input_access(&locks, &consumer), InputAccess::Ready);

        assert!(matches!(
            locks.admit(sibling, JobId(0), UnitAccess::Read).unwrap(),
            Admission::Ready(None)
        ));
        assert_eq!(
            reuse.input_access(&locks, &consumer),
            InputAccess::Local(JobId(0))
        );

        // With an actual metadata edge, waiting for a different input's
        // guard would stall a command that can already run.
        consumer.deps.push(dependency(sibling));
        reuse.pending.insert(sibling, Plan::Command);
        assert_eq!(
            reuse.input_access(&locks, &consumer),
            InputAccess::Unavailable
        );
    }

    #[test]
    fn mandatory_command_with_an_independent_dirty_reason() {
        let mut reuse = Reuse::default();
        let index = UnitIndex(0);
        let observation = UnitObservation {
            fingerprint: Fingerprint::new().into(),
            hash_path: "lib-test".into(),
            dirty_reason: Some(DirtyReason::FreshBuild),
            publication: Observation::Invalid,
        };
        reuse.plan(
            index,
            &UnitLocks::default(),
            RebuildPolicy::Always,
            &observation,
        );
        assert!(matches!(reuse.pending[&index], Plan::Command));
    }
}
