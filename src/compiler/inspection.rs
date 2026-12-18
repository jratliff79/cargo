//! Physical unit lock paths and their logical owners.

use std::path::{Path, PathBuf};

use cargo_util::collections::IndexMap;

use super::layout::{BuildDirAccess, BuildDirUse};
use super::{BuildRunner, Unit, UnitIndex};

/// A short borrow of the runner that owns the matching layout and keys.
/// Inspection is all-or-nothing: the scheduler returns on a busy key
/// before callers can borrow this view. After a release, the key must
/// have been reacquired for this unit before another read.
pub(super) struct UnitRead<'a, 'b, 'gctx> {
    runner: &'a BuildRunner<'b, 'gctx>,
    unit: &'a Unit,
}

impl<'a, 'b, 'gctx> UnitRead<'a, 'b, 'gctx> {
    pub(super) fn dep_info(&self) -> PathBuf {
        self.runner.files().fingerprint_file_path(self.unit, "dep-")
    }

    pub(super) fn marker(&self) -> PathBuf {
        self.runner.files().fingerprint_file_path(self.unit, "")
    }

    pub(super) fn output_hash(&self) -> PathBuf {
        self.runner.files().output_hash_path(self.unit)
    }

    pub(super) fn require(runner: &'a BuildRunner<'b, 'gctx>, unit: &'a Unit) -> Self {
        let access = runner.files().layout(unit.kind).build_dir().access();
        match (runner.build_dir_use(), access) {
            (BuildDirUse::Exclusive, BuildDirAccess::Exclusive { .. }) => {}
            // Ordinary builds retain Cargo's best-effort policy.
            (BuildDirUse::Exclusive, BuildDirAccess::Skipped { .. }) => {}
            (
                BuildDirUse::FineGrained,
                BuildDirAccess::Shared { .. } | BuildDirAccess::Skipped { .. },
            ) => {
                let index = runner.bcx.unit_to_index[unit];
                assert!(
                    runner.locks.is_readable(index),
                    "unprotected read of {unit:?}"
                );
            }
            _ => unreachable!("build directory request and access disagree"),
        }
        Self { runner, unit }
    }

    pub(super) fn runner(&self) -> &'a BuildRunner<'b, 'gctx> {
        self.runner
    }

    pub(super) fn unit(&self) -> &'a Unit {
        self.unit
    }
}

/// Dense index of one physical lock in a compilation attempt.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct LockKey(pub(super) usize);

/// Maps dense unit indices to lock paths and groups units that share one.
pub(super) struct UnitKeys {
    by_unit: Vec<LockKey>,
    groups: IndexMap<PathBuf, Vec<UnitIndex>>,
}

impl UnitKeys {
    /// Paths are in dense [`UnitIndex`] order, starting at zero.
    pub(super) fn from_paths(paths: impl ExactSizeIterator<Item = PathBuf>) -> Self {
        let mut by_unit = Vec::with_capacity(paths.len());
        let mut groups = IndexMap::<PathBuf, Vec<UnitIndex>>::with_capacity_and_hasher(
            paths.len(),
            Default::default(),
        );
        for (index, path) in paths.enumerate() {
            let entry = groups.entry(path);
            by_unit.push(LockKey(entry.index()));
            entry.or_default().push(UnitIndex(index as u64));
        }
        Self { by_unit, groups }
    }

    pub(super) fn key(&self, index: UnitIndex) -> LockKey {
        self.by_unit[index.0 as usize]
    }

    pub(super) fn len(&self) -> usize {
        self.groups.len()
    }

    pub(super) fn members(&self, key: LockKey) -> &[UnitIndex] {
        &self.groups[key.0]
    }

    pub(super) fn path(&self, key: LockKey) -> &Path {
        self.groups.get_index(key.0).unwrap().0
    }

    /// A dirty job will release its group's reader. No observation of a
    /// member, or of a fingerprint calculated using that member, survives
    /// the gap. Walk each group once, even if aliases introduce a cycle.
    pub(super) fn provisional<'a>(
        &self,
        writers: impl Iterator<Item = UnitIndex>,
        mut consumers: impl FnMut(UnitIndex) -> &'a [UnitIndex],
    ) -> Vec<bool> {
        let mut provisional = vec![false; self.len()];
        let mut pending = Vec::new();
        let mut mark = |unit, pending: &mut Vec<_>| {
            let key = self.key(unit);
            if !std::mem::replace(&mut provisional[key.0], true) {
                pending.push(key);
            }
        };
        for writer in writers {
            mark(writer, &mut pending);
        }
        while let Some(key) = pending.pop() {
            for &unit in self.members(key) {
                for &consumer in consumers(unit) {
                    mark(consumer, &mut pending);
                }
            }
        }
        provisional
    }

    pub(super) fn register(runner: &BuildRunner<'_, '_>) -> Self {
        // Restore the unit graph's index order so lock groups and their
        // members have a stable order independent of hash table iteration.
        let indices = &runner.bcx.unit_to_index;
        let mut units = vec![None; indices.len()];
        for (unit, index) in indices {
            units[index.0 as usize] = Some(unit);
        }
        let files = runner.files();
        Self::from_paths(
            units
                .into_iter()
                .map(|unit| files.build_unit_lock(unit.expect("unit indices must be dense"))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_can_turn_a_dependency_chain_into_a_cycle() {
        // The graph has edges 0 -> 1 -> 2 -> 3. Units 0 and 2 share a lock,
        // so propagating from 2 also visits 0 and returns to the same group.
        let keys = UnitKeys::from_paths(["a", "b", "a", "c"].into_iter().map(PathBuf::from));
        let mut visits = [0; 4];
        let provisional = keys.provisional(std::iter::once(UnitIndex(2)), |unit| {
            visits[unit.0 as usize] += 1;
            match unit.0 {
                0 => &[UnitIndex(1)],
                1 => &[UnitIndex(2)],
                2 => &[UnitIndex(3)],
                _ => &[],
            }
        });
        assert_eq!(provisional, [true; 3]);
        assert_eq!(visits, [1; 4]);
    }

    #[test]
    fn empty_graph_has_no_provisional_units() {
        let keys = UnitKeys::from_paths(std::iter::empty());
        let provisional = keys.provisional(std::iter::empty(), |_| unreachable!());
        assert!(provisional.is_empty());
    }

    #[test]
    fn provisional_sibling_reaches_earlier_consumers() {
        // Two documents share a directory. Only the second is dirty,
        // but the first already contributed to a consumer's fingerprint.
        let keys = UnitKeys::from_paths(
            ["app", "doc", "doc", "other", "root", "app"]
                .into_iter()
                .map(PathBuf::from),
        );
        assert_eq!(keys.len(), 4);
        let doc = keys.key(UnitIndex(1));
        assert_eq!(keys.path(doc), Path::new("doc"));
        assert_eq!(keys.members(doc), &[UnitIndex(1), UnitIndex(2)]);
        let consumers = |producer: UnitIndex| -> &'static [UnitIndex] {
            match producer.0 {
                1 => &[UnitIndex(0)],
                // Propagation crosses a second alias group before reaching the root.
                5 => &[UnitIndex(4)],
                _ => &[],
            }
        };
        for writers in [vec![], vec![UnitIndex(2)], vec![UnitIndex(1), UnitIndex(2)]] {
            let dirty = !writers.is_empty();
            let provisional = keys.provisional(writers.into_iter(), consumers);
            assert_eq!(provisional, [dirty, dirty, false, dirty]);
        }
    }
}
