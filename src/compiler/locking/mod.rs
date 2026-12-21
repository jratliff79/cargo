//! Scheduler-owned protection for a single compilation attempt.
//!
//! Several graph nodes can share a physical lock. Keep a single descriptor
//! for each such group, including on platforms with process-scoped locks.
//! Workers never open, convert or release these locks.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, bail, ensure};
use cargo_util::collections::{HashMap, HashSet};

use super::UnitIndex;
use super::fingerprint::UnitStoragePublisher;
use super::inspection::{LockKey, UnitKeys};
use super::job_queue::JobId;
use crate::CargoResult;
use crate::util::flock::{UnitAccess, UnitGuard, UnitProbe, probe_unit};

mod budget;
#[cfg(test)]
mod tests;
mod uses;
pub(super) use self::budget::GuardBudget;
use self::budget::{DESCRIPTORS_PER_WORKER, worker_capacity, worker_slots};
pub(super) use self::uses::UnitUses;

#[derive(Debug)]
pub(crate) enum RetryReason {
    Conflict(PathBuf),
    DescriptorPressure,
    SkippedInput,
    GeneratorChanged,
}

impl fmt::Display for RetryReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict(path) => write!(f, "contention on unit lock `{}`", path.display()),
            Self::DescriptorPressure => f.write_str("insufficient file descriptors for unit locks"),
            Self::GeneratorChanged => f.write_str("changed cached generator evidence"),
            Self::SkippedInput => {
                f.write_str("a skipped input that needs protection with `--compile-time-deps`")
            }
        }
    }
}

pub(crate) struct Recovery {
    pub(crate) reason: RetryReason,
    pub(super) unresolved: HashSet<UnitIndex>,
}

/// A worker may have started on early metadata when an input is shared.
/// Order its last input read against the conversion, so even a worker
/// finishing during a failed conversion cannot publish a successful result.
#[derive(Debug, Default)]
pub(super) struct Attempt {
    protection: Mutex<InputProtection>,
}

#[derive(Debug, Default)]
enum InputProtection {
    #[default]
    Held,
    Lost,
}

impl Attempt {
    pub(super) fn check_inputs(&self) -> CargoResult<()> {
        ensure!(
            matches!(*self.protection.lock().unwrap(), InputProtection::Held),
            "cannot publish outputs after losing a unit lock"
        );
        Ok(())
    }

    fn share(
        &self,
        guard: UnitGuard,
        convert: impl FnOnce(UnitGuard) -> std::io::Result<UnitGuard>,
    ) -> std::io::Result<UnitGuard> {
        let mut protection = self.protection.lock().unwrap();
        if let InputProtection::Lost = *protection {
            return Ok(guard);
        }
        convert(guard).inspect_err(|_| *protection = InputProtection::Lost)
    }
}

/// A plan identifies a job, but conveys no permission to write. The allocation
/// remains live while any job can still refer to this attempt.
pub(super) struct Identity {
    attempt: Arc<Attempt>,
    unit: UnitIndex,
    key: LockKey,
}

pub(super) struct WriteReservation(Identity);

impl WriteReservation {
    pub(super) fn check(self, expected: Identity) -> CargoResult<Arc<Attempt>> {
        ensure!(
            Arc::ptr_eq(&self.0.attempt, &expected.attempt)
                && self.0.unit == expected.unit
                && self.0.key == expected.key,
            "unit write reservation does not match the pending job"
        );
        Ok(self.0.attempt)
    }
}

/// Which checks remain before admitting a provisional job.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AdmissionProbe {
    Initial,
    /// A busy candidate can try shared access even without a worker.
    BusyAtPlanning,
    Retry,
    /// A shared check missed while there was no available job slot.
    WriteOnly,
}

pub(super) enum Admission {
    Ready(Option<WriteReservation>),
    Local(JobId),
    External(UnitAccess),
    Retry(RetryReason),
}

/// Local waits have a terminal event. Only external waits need another probe.
pub(super) enum SharedProbe<T> {
    Ready(T),
    Local(JobId),
    External,
    Unavailable,
}

/// Whether a consumer can validate a finished input.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum InputAccess {
    Ready,
    Local(JobId),
    Unavailable,
}

/// Which protection to restore when a temporary reader is released.
pub(super) enum Reader {
    Busy,
    Idle,
    Retained,
}

enum Protection {
    Held {
        guard: UnitGuard,
    },
    /// A writer prevented inspection during planning. No guard is retained.
    Busy,
    Idle,
    Unsupported,
    /// No remaining job or finalization step may access this key.
    Released,
}

impl Protection {
    fn access(&self) -> Option<UnitAccess> {
        match self {
            Self::Held { guard } => Some(guard.access()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Owner {
    id: JobId,
    unit: UnitIndex,
}

struct Group {
    protection: Protection,
    owner: Option<Owner>,
    exposed: bool,
    remaining: usize,
}

/// Several jobs may replace the same local output reference even under
/// directory exclusion. Only the last replacement contributes to the set.
struct SharedOutput {
    owner: Option<JobId>,
    remaining: usize,
    candidate: Option<String>,
    repair: Option<UnitStoragePublisher>,
}

#[derive(Default)]
struct Outputs {
    aliases: HashMap<UnitIndex, usize>,
    groups: Vec<SharedOutput>,
}

impl Outputs {
    fn get(&self, unit: UnitIndex) -> Option<&SharedOutput> {
        self.aliases.get(&unit).map(|&index| &self.groups[index])
    }

    fn get_mut(&mut self, unit: UnitIndex) -> Option<&mut SharedOutput> {
        self.aliases
            .get(&unit)
            .map(|&index| &mut self.groups[index])
    }

    fn settle(
        &mut self,
        unit: UnitIndex,
        id: JobId,
        result: &mut CargoResult<Option<String>>,
    ) -> CargoResult<Option<String>> {
        let Some(output) = self.get_mut(unit) else {
            return Ok(result.as_mut().ok().and_then(Option::take));
        };
        ensure!(output.owner == Some(id), "unexpected job for shared output");
        output.owner = None;
        output.remaining -= 1;
        match result {
            Err(_) => {
                output.repair = None;
                output.candidate = None;
            }
            Ok(hash @ Some(_)) => output.candidate = hash.take(),
            Ok(None) => {}
        }
        if output.remaining == 0 {
            if let Some(repair) = output.repair.take() {
                output.candidate = repair.store()?;
            }
            return Ok(output.candidate.take());
        }
        Ok(None)
    }
}

/// There is at most one command per unit in an attempt. Even a pipelined
/// consumer can only start after its producer has started. Thus their two
/// successful terminal events suffice to discharge an edge in either order.
#[derive(Default)]
struct Inputs {
    consumers: HashMap<UnitIndex, Vec<UnitIndex>>,
    provisional: HashSet<UnitIndex>,
    committed: HashSet<UnitIndex>,
}

impl Inputs {
    fn unresolved(&self) -> HashSet<UnitIndex> {
        let mut unresolved = HashSet::default();
        for producer in &self.provisional {
            if let Some(consumers) = self.consumers.get(producer) {
                for consumer in consumers {
                    if !self.committed.contains(producer) || !self.committed.contains(consumer) {
                        unresolved.insert(*consumer);
                    }
                }
            }
        }
        unresolved
    }
}

/// Which part of inspection could not run during planning.
enum DeferredInspection {
    /// A writer prevented both directory setup and fingerprint inspection.
    Busy,
    /// The directories are ready, but an input could not be inspected.
    Dependency,
}

#[derive(Default)]
pub(super) struct UnitLocks {
    attempt: Option<Arc<Attempt>>,
    keys: Option<UnitKeys>,
    groups: Vec<Group>,
    outputs: Outputs,
    inputs: Inputs,
    /// Missing a planning observation, directly or through a fingerprint edge.
    deferred: HashMap<UnitIndex, DeferredInspection>,
    unresolved: HashSet<UnitIndex>,
    /// Descriptor slots left for workers after charging the guard budget.
    worker_slots: Option<usize>,
    /// Reserved physical keys with no live guard. Unsupported keys give no credit.
    vacant_keys: usize,
    retained_writers: usize,
}

impl UnitLocks {
    pub(super) fn add_input(&mut self, consumer: UnitIndex, producer: UnitIndex) {
        // Fingerprints are calculated dependency-first, so a single pass over
        // the actual fingerprint edges also identifies affected consumers.
        if self.is_deferred(producer) {
            self.deferred
                .entry(consumer)
                .or_insert(DeferredInspection::Dependency);
        }
        self.inputs
            .consumers
            .entry(producer)
            .or_default()
            .push(consumer);
    }

    pub(super) fn admit(
        &mut self,
        unit: UnitIndex,
        id: JobId,
        access: UnitAccess,
    ) -> CargoResult<Admission> {
        let output = self.outputs.get_mut(unit);
        if let Some(owner) = output.as_ref().and_then(|o| o.owner) {
            return Ok(Admission::Local(owner));
        }
        let mut reservation = None;
        if let Some(keys) = &self.keys {
            let key = keys.key(unit);
            let group = &mut self.groups[key.0];
            if let Some(owner) = group.owner {
                return Ok(Admission::Local(owner.id));
            }
            match group.protection {
                Protection::Released => bail!(
                    "unit admission after the last use of `{}`",
                    keys.path(key).display()
                ),
                _ if access == UnitAccess::Read => {}
                Protection::Busy | Protection::Idle => match probe_unit(keys.path(key), access)? {
                    UnitProbe::Acquired { guard } => {
                        self.vacant_keys -= 1;
                        group.protection = Protection::Held { guard };
                        self.retained_writers += 1;
                    }
                    UnitProbe::Skipped => bail!(
                        "locking became unsupported for `{}`",
                        keys.path(key).display()
                    ),
                    UnitProbe::Busy { blocker } => return Ok(Admission::External(blocker)),
                    UnitProbe::Exhausted => {
                        return Ok(Admission::Retry(RetryReason::DescriptorPressure));
                    }
                },
                Protection::Held { ref guard } if guard.access() == UnitAccess::Read => {
                    bail!("cannot upgrade a live shared unit lock")
                }
                Protection::Held { .. } | Protection::Unsupported => {}
            }
            if access == UnitAccess::Write {
                reservation = Some(WriteReservation(Identity {
                    attempt: self.attempt.as_ref().unwrap().clone(),
                    unit,
                    key,
                }));
            }
            // A doctest has no outputs. Actual reuse checks the matching
            // validated unit and its live read protection before dispatch.
            group.owner = Some(Owner { id, unit });
        }
        if let Some(output) = output {
            output.owner = Some(id);
        }
        Ok(Admission::Ready(reservation))
    }

    /// Borrow the current guard or try a temporary reader without upgrading
    /// or opening a second descriptor on a process-scoped lock.
    pub(super) fn borrow_reader(&mut self, unit: UnitIndex) -> CargoResult<SharedProbe<Reader>> {
        if let Some(owner) = self.outputs.get(unit).and_then(|output| output.owner) {
            return Ok(SharedProbe::Local(owner));
        }
        let keys = self.keys.as_ref().unwrap();
        let key = keys.key(unit);
        let group = &mut self.groups[key.0];
        if let Some(owner) = group.owner {
            return Ok(SharedProbe::Local(owner.id));
        }
        match group.protection {
            // Either a retained writer or an already shared guard protects
            // the observation. Returning the loan leaves that guard intact.
            Protection::Held { .. } => Ok(SharedProbe::Ready(Reader::Retained)),
            Protection::Unsupported | Protection::Released => Ok(SharedProbe::Unavailable),
            Protection::Idle | Protection::Busy => {
                match probe_unit(keys.path(key), UnitAccess::Read)? {
                    UnitProbe::Acquired { guard } => {
                        let prior = if matches!(group.protection, Protection::Busy) {
                            Reader::Busy
                        } else {
                            Reader::Idle
                        };
                        self.vacant_keys -= 1;
                        group.protection = Protection::Held { guard };
                        Ok(SharedProbe::Ready(prior))
                    }
                    UnitProbe::Busy { .. } => Ok(SharedProbe::External),
                    UnitProbe::Exhausted => Ok(SharedProbe::Unavailable),
                    UnitProbe::Skipped => bail!(
                        "locking became unsupported for `{}`",
                        keys.path(key).display()
                    ),
                }
            }
        }
    }

    /// A skipped input has no job to repeat a missing inspection or
    /// reacquire a released guard. Unsupported keys had no guard to lose.
    pub(super) fn can_keep_skipped_input(&self, unit: UnitIndex, provisional: &[bool]) -> bool {
        self.keys.as_ref().is_none_or(|keys| {
            self.is_readable(unit) && (!provisional[keys.key(unit).0] || !self.holds_guard(unit))
        })
    }

    pub(super) fn can_share(&self, unit: UnitIndex) -> bool {
        self.keys.as_ref().is_some_and(|keys| {
            matches!(
                &self.groups[keys.key(unit).0].protection,
                Protection::Held { guard } if guard.can_downgrade()
            )
        })
    }

    pub(super) fn consumers(&self, producer: UnitIndex) -> &[UnitIndex] {
        self.inputs
            .consumers
            .get(&producer)
            .map_or(&[], Vec::as_slice)
    }

    fn drop_guard(&mut self, key: LockKey) {
        let group = &mut self.groups[key.0];
        assert!(group.owner.is_none());
        if let Some(access) = group.protection.access() {
            if access == UnitAccess::Write {
                self.retained_writers -= 1;
            }
            self.vacant_keys += 1;
            group.protection = Protection::Idle;
        }
    }

    pub(super) fn expose(&mut self, unit: UnitIndex) {
        if let Some(keys) = &self.keys {
            self.groups[keys.key(unit).0].exposed = true;
        }
    }

    pub(super) fn holds_guard(&self, unit: UnitIndex) -> bool {
        self.keys.as_ref().is_some_and(|keys| {
            matches!(
                self.groups[keys.key(unit).0].protection,
                Protection::Held { .. }
            )
        })
    }

    pub(super) fn holds_writer(&self) -> bool {
        self.retained_writers != 0
    }

    pub(super) fn identity(&self, unit: UnitIndex) -> Option<Identity> {
        self.keys.as_ref().map(|keys| Identity {
            attempt: self.attempt.as_ref().unwrap().clone(),
            unit,
            key: keys.key(unit),
        })
    }

    /// A consumer can own its input's guard when both are in the same
    /// group. Another sibling must finish before we read that input.
    pub(super) fn input_access(&self, consumer: UnitIndex, input: UnitIndex) -> InputAccess {
        let Some(keys) = &self.keys else {
            return InputAccess::Unavailable;
        };
        let group = &self.groups[keys.key(input).0];
        if !matches!(group.protection, Protection::Held { .. }) {
            return InputAccess::Unavailable;
        }
        match group.owner {
            Some(owner) if owner.unit != consumer => InputAccess::Local(owner.id),
            _ => InputAccess::Ready,
        }
    }

    pub(super) fn inspect(
        &mut self,
        keys: UnitKeys,
        mut budget: GuardBudget,
    ) -> CargoResult<Option<RetryReason>> {
        if budget
            .slots()
            .is_some_and(|slots| slots < DESCRIPTORS_PER_WORKER)
        {
            return Ok(Some(RetryReason::DescriptorPressure));
        }
        self.groups.reserve(keys.len());
        for index in 0..keys.len() {
            let key = LockKey(index);
            let probe = probe_unit(keys.path(key), UnitAccess::Read)?;
            if !budget.account(&probe) {
                return Ok(Some(RetryReason::DescriptorPressure));
            }
            let protection = match probe {
                UnitProbe::Acquired { guard } => Protection::Held { guard },
                UnitProbe::Busy { .. } => {
                    self.vacant_keys += 1;
                    for &member in keys.members(key) {
                        self.deferred.insert(member, DeferredInspection::Busy);
                    }
                    Protection::Busy
                }
                UnitProbe::Exhausted => return Ok(Some(RetryReason::DescriptorPressure)),
                UnitProbe::Skipped => Protection::Unsupported,
            };
            self.groups.push(Group {
                protection,
                owner: None,
                exposed: false,
                remaining: keys.members(key).len(),
            });
        }
        self.worker_slots = budget.slots();
        self.attempt = Some(Arc::default());
        self.keys = Some(keys);
        Ok(None)
    }

    pub(super) fn is_busy(&self, unit: UnitIndex) -> bool {
        self.keys.as_ref().is_some_and(|keys| {
            matches!(self.groups[keys.key(unit).0].protection, Protection::Busy)
        })
    }

    pub(super) fn is_deferred(&self, unit: UnitIndex) -> bool {
        self.deferred.contains_key(&unit)
    }

    pub(super) fn is_readable(&self, unit: UnitIndex) -> bool {
        self.keys.as_ref().is_none_or(|keys| {
            let group = &self.groups[keys.key(unit).0];
            matches!(
                group.protection,
                Protection::Held { .. } | Protection::Unsupported
            ) && group.owner.is_none_or(|owner| owner.unit == unit)
        })
    }

    pub(super) fn is_released(&self, unit: UnitIndex) -> bool {
        self.keys.as_ref().is_some_and(|keys| {
            matches!(
                self.groups[keys.key(unit).0].protection,
                Protection::Released
            )
        })
    }

    pub(super) fn is_shared(&self, unit: UnitIndex) -> bool {
        self.keys.as_ref().is_some_and(|keys| {
            self.groups[keys.key(unit).0].protection.access() == Some(UnitAccess::Read)
        })
    }

    pub(super) fn keys(&self) -> Option<&UnitKeys> {
        self.keys.as_ref()
    }

    pub(super) fn matches(&self, unit: UnitIndex, identity: Option<&Identity>) -> bool {
        match (&self.keys, identity) {
            (None, None) => true,
            (Some(keys), Some(identity)) => {
                Arc::ptr_eq(self.attempt.as_ref().unwrap(), &identity.attempt)
                    && unit == identity.unit
                    && keys.key(unit) == identity.key
                    && self.is_readable(unit)
            }
            _ => false,
        }
    }

    pub(super) fn must_rebuild(&self, unit: UnitIndex) -> bool {
        self.unresolved.contains(&unit)
    }

    /// Aliases can replace the same reference until the last replay. A
    /// successful replacement has already supplied the final candidate.
    pub(super) fn needs_reference(&self, unit: UnitIndex) -> bool {
        self.outputs
            .get(unit)
            .is_none_or(|output| output.remaining == 1 && output.candidate.is_none())
    }

    /// Each writer must prepare its own directories, even when another
    /// member of the group has already acquired or released the lock.
    pub(super) fn needs_setup(&self, unit: UnitIndex) -> bool {
        matches!(self.deferred.get(&unit), Some(DeferredInspection::Busy))
    }

    pub(super) fn recover(&mut self, recovery: Recovery, layouts: usize) {
        // Directory exclusion removes the unit guards, but concurrent
        // commands still need descriptors. Measure again under the new locks.
        self.worker_slots = worker_slots(0, layouts);
        self.unresolved = recovery.unresolved;
    }

    pub(super) fn recovery(&self, reason: RetryReason) -> Recovery {
        Recovery {
            reason,
            unresolved: self.inputs.unresolved(),
        }
    }

    pub(super) fn release(&mut self, key: LockKey) {
        if self.groups[key.0].protection.access() == Some(UnitAccess::Read) {
            self.drop_guard(key);
        }
        // A peer may replace these inputs even if we never admit a writer.
        self.inputs
            .provisional
            .extend(self.keys.as_ref().unwrap().members(key));
    }

    fn release_finished(&mut self, key: LockKey) {
        self.drop_guard(key);
        // Even a best-effort root must skip recursive reads if its
        // dependencies have been released.
        self.groups[key.0].protection = Protection::Released;
        tracing::trace!(
            "completed unit lock {} (released after last use)",
            self.keys.as_ref().unwrap().path(key).display()
        );
    }

    pub(super) fn replacing(&mut self, unit: UnitIndex) {
        if let Some(output) = self.outputs.get_mut(unit) {
            output.candidate = None;
            output.repair = None;
        }
    }

    pub(super) fn return_reader(&mut self, unit: UnitIndex, reader: Reader) {
        let key = self.keys.as_ref().unwrap().key(unit);
        self.groups[key.0].protection = match reader {
            Reader::Busy => Protection::Busy,
            Reader::Idle => Protection::Idle,
            Reader::Retained => return,
        };
        self.vacant_keys += 1;
    }

    pub(super) fn reused(
        &mut self,
        unit: UnitIndex,
        hash: String,
        manifest: &mut BTreeSet<String>,
    ) {
        if let Some(output) = self.outputs.get_mut(unit) {
            output.candidate = Some(hash);
        } else {
            manifest.insert(hash);
        }
    }

    pub(super) fn settle(
        &mut self,
        unit: UnitIndex,
        id: JobId,
        result: &mut CargoResult<Option<String>>,
        manifest: &mut BTreeSet<String>,
    ) -> CargoResult<()> {
        if let Some(keys) = &self.keys {
            let key = keys.key(unit);
            let group = &mut self.groups[key.0];
            ensure!(
                group.owner == Some(Owner { id, unit }),
                "unexpected job for unit lock"
            );
            group.owner = None;
            if result.is_ok() {
                group.exposed = true;
                if self.inputs.provisional.contains(&unit) {
                    self.inputs.committed.insert(unit);
                }
            } else if !group.exposed
                && (group.protection.access() == Some(UnitAccess::Write)
                    || self.inputs.provisional.contains(&unit))
            {
                // A failed job can hold either a writer or a reader acquired
                // for replay. Keep readers used for planning intact.
                self.drop_guard(key);
            }
        }
        if let Some(hash) = self.outputs.settle(unit, id, result)? {
            manifest.insert(hash);
        }
        Ok(())
    }

    /// Called after a successful publication and any dependent observations.
    /// The last sibling can share the key, even if early consumers are running.
    pub(super) fn share_completed(&mut self, unit: UnitIndex) -> CargoResult<()> {
        self.share_completed_with(unit, UnitGuard::try_downgrade)
    }

    fn share_completed_with(
        &mut self,
        unit: UnitIndex,
        share: impl FnOnce(UnitGuard) -> std::io::Result<UnitGuard>,
    ) -> CargoResult<()> {
        let Some(keys) = &self.keys else {
            return Ok(());
        };
        let key = keys.key(unit);
        let group = &mut self.groups[key.0];
        group.remaining -= 1;
        if group.remaining == 0 {
            group.protection = match std::mem::replace(&mut group.protection, Protection::Idle) {
                Protection::Held { guard } if guard.access() == UnitAccess::Write => {
                    self.retained_writers -= 1;
                    let guard = self
                        .attempt
                        .as_ref()
                        .unwrap()
                        .share(guard, share)
                        .inspect_err(|_| self.vacant_keys += 1)
                        .with_context(|| {
                            format!(
                                "lost exclusive access while sharing unit lock `{}`",
                                keys.path(key).display()
                            )
                        })?;
                    let access = guard.access();
                    if access == UnitAccess::Write {
                        self.retained_writers += 1;
                    }
                    tracing::trace!(?access, "completed unit lock {}", keys.path(key).display());
                    Protection::Held { guard }
                }
                previous => previous,
            };
        }
        Ok(())
    }

    pub(super) fn share_outputs(
        &mut self,
        members: &[UnitIndex],
        hash: Option<String>,
        repair: Option<UnitStoragePublisher>,
    ) {
        let index = self.outputs.groups.len();
        self.outputs.groups.push(SharedOutput {
            owner: None,
            remaining: members.len(),
            candidate: hash,
            repair,
        });
        for &unit in members {
            assert!(self.outputs.aliases.insert(unit, index).is_none());
        }
    }

    /// Charge one descriptor per live or prospective build cache lease.
    pub(super) fn worker_limit(&self, leases: usize) -> usize {
        // A probe can reclaim one vacant slot and start a worker. Charge
        // both before admission. The next limit may fall below the number
        // running, but their descriptors still fit until a worker finishes.
        // A completion can also borrow one temporary reader to sample
        // a pending consumer. That descriptor uses the transient reserve.
        self.worker_slots.map_or(usize::MAX, |slots| {
            worker_capacity(
                slots
                    .saturating_add(self.vacant_keys.saturating_sub(1))
                    .saturating_sub(leases),
            )
        })
    }
}
