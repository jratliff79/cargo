//! Apply the sharing policy of the workspace manifest.

use std::collections::BTreeSet;

use super::{BuildRunner, Unit};
use crate::workspace::BuildCacheSharing;

/// Decide whether the policy keeps the result of a unit in this worktree.
///
/// A package that is not shared affects its own results. If a macro contains
/// it, the policy extends to every compilation that can expand the macro.
/// Other consumers identify the package by the contents of its library.
pub(super) fn policy(runner: &BuildRunner<'_, '_>, unit: &Unit) -> BuildCacheSharing {
    let local = |unit: &Unit| {
        let name = unit.pkg.name();
        runner.bcx.ws.build_cache_sharing(name.as_str()) == BuildCacheSharing::Local
    };
    if local(unit) {
        return BuildCacheSharing::Local;
    }
    let mut seen = BTreeSet::new();
    let mut pending = vec![(unit, Reached::Directly)];
    while let Some((parent, reached)) = pending.pop() {
        for dep in runner.unit_deps(parent).iter().map(|edge| &edge.unit) {
            let reached = if dep.target.proc_macro() {
                Reached::ThroughMacro
            } else {
                reached
            };
            if reached == Reached::ThroughMacro && local(dep) {
                return BuildCacheSharing::Local;
            }
            // The request contains the output of a build script.
            if reached == Reached::Directly && dep.mode.is_run_custom_build() {
                continue;
            }
            if seen.insert((runner.bcx.unit_to_index[dep], reached)) {
                pending.push((dep, reached));
            }
        }
    }
    BuildCacheSharing::Shared
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reached {
    Directly,
    ThroughMacro,
}
