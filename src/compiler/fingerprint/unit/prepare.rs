//! Inputs and results of unit preparation.

use std::path::Path;

use super::write::DirtyUnit;

/// What [`prepare_unit`](super::super::prepare_unit) needs to know about the work of a unit.
pub(in crate::compiler) enum UnitPreparation<'a> {
    /// A rustc or rustdoc invocation, including compilation of a build
    /// script executable.
    Compilation {
        /// Whether to rebuild the unit even if it is up-to-date.
        rebuild: RebuildPolicy,
        /// The diagnostics cached by the unit's previous build.
        message_cache_path: &'a Path,
    },
    /// Running a build script or using its configured override. Both use
    /// the script's outputs to update the fingerprint and cache no diagnostics.
    BuildScriptRun,
}

impl UnitPreparation<'_> {
    pub(in crate::compiler::fingerprint) fn rebuild(&self) -> RebuildPolicy {
        match self {
            UnitPreparation::Compilation { rebuild, .. } => *rebuild,
            UnitPreparation::BuildScriptRun => RebuildPolicy::IfStale,
        }
    }
}

/// Whether a unit is rebuilt when its fingerprint shows it is up-to-date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::compiler) enum RebuildPolicy {
    /// Rebuild only if the unit is out of date.
    IfStale,
    /// Rebuild even if the unit is up-to-date.
    Always,
}

/// The decision made by [`prepare_unit`](super::super::prepare_unit) for a unit.
#[must_use]
pub(in crate::compiler) enum PreparedUnit {
    /// The existing outputs of the unit are up-to-date and can be used.
    Fresh,
    /// The unit must be rebuilt.
    Dirty { unit: DirtyUnit },
}
