//! Keep each physical key live through its last job and transitive consumer.

use cargo_util::collections::HashMap;

use super::Outputs;
use crate::CargoResult;
use crate::compiler::build_runner::CollectedOutput;
use crate::compiler::inspection::{LockKey, UnitKeys};
use crate::compiler::{BuildRunner, Unit, UnitIndex, UserIntent};

/// A key is needed by each of its jobs and by each consumer until that
/// consumer itself has no users. Count direct edges of the full unit graph,
/// including edges omitted by scheduling or fingerprinting. Collapsing
/// aliases can introduce cycles, which safely retain their guards.
#[derive(Default)]
pub(in crate::compiler) struct UnitUses {
    remaining: Vec<usize>,
    ready: Vec<LockKey>,
    pending: Vec<UnitIndex>,
}

impl UnitUses {
    /// Only a successful terminal event consumes a job's use. Metadata,
    /// failed jobs and abandoned work leave their inputs protected.
    pub(in crate::compiler) fn complete(
        &mut self,
        runner: &mut BuildRunner<'_, '_>,
        units: &HashMap<UnitIndex, Unit>,
        unit: UnitIndex,
    ) {
        if self.remaining.is_empty() {
            return;
        }
        let bcx = runner.bcx;
        let locks = &mut runner.locks;
        // Deferred validation reopens the consumer's source and sibling
        // artifacts. Keep its transitive guards until the last producer's
        // terminal event has completed validation on the scheduler thread.
        self.pending.push(unit);
        let keys = locks.keys.as_ref().unwrap();
        let mut index = 0;
        while index < self.pending.len() {
            let consumer = self.pending[index];
            if runner
                .unit_cache
                .as_ref()
                .is_some_and(|cache| cache.waiting_for_inputs(consumer))
            {
                index += 1;
            } else {
                self.pending.swap_remove(index);
                self.consume(keys.key(consumer));
            }
        }
        while let Some(key) = self.ready.pop() {
            locks.release_finished(key);
            let keys = locks.keys.as_ref().unwrap();
            for member in keys.members(key) {
                for dep in &bcx.unit_graph[&units[member]] {
                    self.consume(keys.key(bcx.unit_to_index[&dep.unit]));
                }
            }
        }
    }

    fn consume(&mut self, key: LockKey) {
        let remaining = &mut self.remaining[key.0];
        *remaining = remaining
            .checked_sub(1)
            .expect("unit lock use already consumed");
        if *remaining == 0 {
            self.ready.push(key);
        }
    }

    fn for_keys(keys: &UnitKeys, outputs: &Outputs) -> Self {
        let mut remaining: Vec<_> = (0..keys.len())
            .map(|index| keys.members(LockKey(index)).len())
            .collect();
        // Another sibling may still settle a shared storage reference.
        for &member in outputs.aliases.keys() {
            remaining[keys.key(member).0] += 1;
        }
        Self {
            remaining,
            ready: Vec::new(),
            pending: Vec::new(),
        }
    }

    pub(in crate::compiler) fn new(runner: &BuildRunner<'_, '_>) -> CargoResult<Self> {
        let bcx = runner.bcx;
        let Some(keys) = runner.locks.keys() else {
            return Ok(Self::default());
        };
        // A single root has no independent branch to release. Documentation,
        // test and partial graphs can require additional late reads.
        if runner.locks.inputs.provisional.is_empty()
            || bcx.roots.len() < 2
            || bcx.build_config.compile_time_deps_only
            || !matches!(
                bcx.build_config.intent,
                UserIntent::Check { .. } | UserIntent::Build
            )
            || !runner.collisions.is_empty()
        {
            return Ok(Self::default());
        }
        // When every root is collected, the entire graph stays live.
        // Avoid allocating counters or visiting its dependency edges.
        if bcx
            .roots
            .iter()
            .all(|unit| CollectedOutput::for_unit(unit).is_some())
        {
            return Ok(Self::default());
        }

        let mut uses = Self::for_keys(keys, &runner.locks.outputs);
        let mut pinned = 0;
        // Keep the full closure of each uplifted root for output dep-info.
        // The runner also collects tests, executables and cdylibs at the end.
        // `build --tests` can produce a test binary from a library target.
        for root in &bcx.roots {
            if CollectedOutput::for_unit(root).is_some()
                || runner
                    .outputs(root)?
                    .iter()
                    .any(|file| file.hardlink.is_some())
            {
                uses.remaining[keys.key(bcx.unit_to_index[root]).0] += 1;
                pinned += 1;
            }
        }
        if pinned == bcx.roots.len() {
            return Ok(Self::default());
        }
        // The runner collects script outputs after draining the queue.
        for (unit, deps) in &bcx.unit_graph {
            if unit.mode.is_run_custom_build() || unit.artifact.is_true() {
                uses.remaining[keys.key(bcx.unit_to_index[unit]).0] += 1;
            }
            for dep in deps {
                uses.remaining[keys.key(bcx.unit_to_index[&dep.unit]).0] += 1;
            }
        }
        Ok(uses)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::compiler::locking::UnitLocks;

    const CONSUMER: UnitIndex = UnitIndex(0);
    const SIBLING: UnitIndex = UnitIndex(1);
    const INPUT: UnitIndex = UnitIndex(2);

    fn aliased_keys() -> UnitKeys {
        UnitKeys::from_paths(["shared", "shared", "input"].into_iter().map(PathBuf::from))
    }

    #[test]
    fn alias_cycles_and_shared_references_retain_their_inputs() {
        let keys = aliased_keys();
        let mut locks = UnitLocks::default();
        locks.share_outputs(&[CONSUMER, INPUT], None, None);
        let mut shared = UnitUses::for_keys(&keys, &locks.outputs);
        for unit in [CONSUMER, SIBLING, INPUT] {
            shared.consume(keys.key(unit));
        }
        assert!(shared.ready.is_empty());

        // CONSUMER depends on its sibling SIBLING and on INPUT. A self-edge
        // keeps the group and its other input live after all jobs finish.
        let mut cycle = UnitUses::for_keys(&keys, &Outputs::default());
        cycle.remaining[keys.key(SIBLING).0] += 1;
        cycle.remaining[keys.key(INPUT).0] += 1;
        for unit in [SIBLING, INPUT, CONSUMER] {
            cycle.consume(keys.key(unit));
        }
        assert!(cycle.ready.is_empty());
    }

    #[test]
    fn aliased_consumers_and_a_pipelined_input() {
        let keys = aliased_keys();
        let mut uses = UnitUses::for_keys(&keys, &Outputs::default());
        let input = keys.key(INPUT);
        // The first sibling depends on the input. Even if the second
        // sibling finishes first, neither can discharge the other's use.
        uses.remaining[input.0] += 1;
        uses.consume(keys.key(SIBLING));
        assert!(uses.ready.is_empty());
        uses.consume(keys.key(CONSUMER));
        assert_eq!(uses.ready.pop(), Some(keys.key(CONSUMER)));
        // The consumer finished before the pipelined producer. Removing
        // its edge leaves the producer's own unfinished job.
        uses.consume(input);
        assert!(uses.ready.is_empty());
        uses.consume(input);
        assert_eq!(uses.ready.pop(), Some(input));
    }
}
