//! Inputs and results of unit preparation.

use std::path::Path;

use super::write::DirtyUnit;
use crate::compiler::job_queue::{Job, Work};
use crate::compiler::locking::LockManager;
use crate::util::errors::CargoResult;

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

impl PreparedUnit {
    /// Selects the work to run when both alternatives are already prepared.
    pub(in crate::compiler) fn into_job(
        self,
        lock_manager: &LockManager,
        work: UnitWork,
    ) -> CargoResult<Job> {
        match self {
            Self::Fresh => Ok(Job::new_fresh(work.fresh)),
            Self::Dirty { unit } => unit.into_job(lock_manager, work.dirty),
        }
    }
}

/// Alternative work for reusing or rebuilding a unit.
pub(in crate::compiler) struct UnitWork {
    pub(in crate::compiler) fresh: Work,
    pub(in crate::compiler) dirty: Work,
}

impl UnitWork {
    pub(in crate::compiler) fn noop() -> Self {
        Self {
            fresh: Work::noop(),
            dirty: Work::noop(),
        }
    }
}
