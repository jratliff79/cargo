//! Physical unit lock paths and their logical owners.

use std::path::{Path, PathBuf};

use cargo_util::collections::IndexMap;

use super::UnitIndex;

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
    fn from_paths(paths: impl ExactSizeIterator<Item = PathBuf>) -> Self {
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
