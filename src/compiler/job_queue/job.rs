//! See [`Job`] and [`Work`].

use std::fmt;

use super::JobState;
use crate::compiler::fingerprint::{
    BuildWork, DirtyReason, DirtyUnit, InvalidatedUnit, UnitStoragePublisher,
};
use crate::compiler::locking::{Identity, WriteReservation};
use crate::compiler::{BuildRunner, DeferredCommand, UnitIndex};
use crate::util::CargoResult;

/// Planned work awaiting admission by the scheduler.
#[must_use]
pub struct Job {
    action: Action<PlannedCommand>,
}

#[must_use]
pub(super) enum Action<W> {
    Noop,
    Reuse { unit: ValidatedUnit },
    Build { unit: DirtyUnit, work: W },
}

enum PlannedCommand {
    Prepared(BuildWork),
    Deferred(DeferredCommand),
}

#[must_use]
pub(super) enum ReadyJob {
    Noop,
    Reuse {
        unit: ValidatedUnit,
    },
    Build {
        unit: InvalidatedUnit,
        work: BuildWork,
    },
}

impl ReadyJob {
    pub(super) fn run(self, state: &JobState<'_, '_>) -> CargoResult<Option<String>> {
        match self {
            Self::Noop => Ok(None),
            Self::Reuse { unit } => unit.run(state),
            Self::Build { unit, work } => unit.run(state, work),
        }
    }
}

/// A replay and any storage repair belong to the unit whose outputs
/// were accepted. Check that its protection is still live at dispatch.
#[must_use]
pub(super) struct ValidatedUnit {
    identity: Option<Identity>,
    index: UnitIndex,
    work: Work,
    repair: Option<UnitStoragePublisher>,
}

impl ValidatedUnit {
    fn check(&self, runner: &BuildRunner<'_, '_>, index: UnitIndex) -> CargoResult<()> {
        anyhow::ensure!(
            index == self.index && runner.locks.matches(index, self.identity.as_ref()),
            "invalid reuse job"
        );
        Ok(())
    }

    fn run(self, state: &JobState<'_, '_>) -> CargoResult<Option<String>> {
        self.work.call(state)?;
        match self.repair {
            Some(repair) => repair.store(),
            None => Ok(None),
        }
    }
}

/// The basic unit of work.
///
/// Each proc should send its description before starting.
/// It should send either once or close immediately.
pub struct Work {
    inner: Box<dyn FnOnce(&JobState<'_, '_>) -> CargoResult<()> + Send>,
}

impl Work {
    /// Creates a unit of work.
    pub fn new<F>(f: F) -> Work
    where
        F: FnOnce(&JobState<'_, '_>) -> CargoResult<()> + Send + 'static,
    {
        Work { inner: Box::new(f) }
    }

    /// Creates a unit of work that does nothing.
    pub fn noop() -> Work {
        Work::new(|_| Ok(()))
    }

    /// Consumes this work by running it.
    pub fn call(self, tx: &JobState<'_, '_>) -> CargoResult<()> {
        (self.inner)(tx)
    }

    /// Creates a new unit of work that chains `next` after ourself.
    pub fn then(self, next: Work) -> Work {
        Work::new(move |state| {
            self.call(state)?;
            next.call(state)
        })
    }
}

impl Action<BuildWork> {
    pub(super) fn admit(self, reservation: Option<WriteReservation>) -> CargoResult<ReadyJob> {
        Ok(match self {
            Self::Noop => ReadyJob::Noop,
            Self::Reuse { unit } => ReadyJob::Reuse { unit },
            Self::Build { unit, work } => ReadyJob::Build {
                unit: unit.admit(reservation)?,
                work,
            },
        })
    }

    pub(super) fn dirty_reason(&self) -> Option<&DirtyReason> {
        match self {
            Self::Noop | Self::Reuse { .. } => None,
            Self::Build { unit, .. } => Some(unit.reason()),
        }
    }
}

impl Job {
    pub(in crate::compiler) fn build(unit: DirtyUnit, work: BuildWork) -> Job {
        Job {
            action: Action::Build {
                unit,
                work: PlannedCommand::Prepared(work),
            },
        }
    }

    pub(in crate::compiler) fn build_deferred(unit: DirtyUnit, command: DeferredCommand) -> Job {
        Job {
            action: Action::Build {
                unit,
                work: PlannedCommand::Deferred(command),
            },
        }
    }

    pub(super) fn check(&self, runner: &BuildRunner<'_, '_>, index: UnitIndex) -> CargoResult<()> {
        if let Action::Reuse { unit } = &self.action {
            unit.check(runner, index)?;
        }
        Ok(())
    }

    pub(super) fn is_dirty(&self) -> bool {
        matches!(self.action, Action::Build { .. })
    }

    pub(in crate::compiler) fn noop() -> Job {
        Job {
            action: Action::Noop,
        }
    }

    /// Resolve a deferred command before announcing the job or
    /// invalidating its previous fingerprint.
    pub(super) fn resolve_command(
        self,
        prepare: impl FnOnce(DeferredCommand) -> CargoResult<BuildWork>,
    ) -> CargoResult<Action<BuildWork>> {
        Ok(match self.action {
            Action::Noop => Action::Noop,
            Action::Reuse { unit } => Action::Reuse { unit },
            Action::Build { unit, work } => {
                let work = match work {
                    PlannedCommand::Prepared(work) => work,
                    PlannedCommand::Deferred(command) => prepare(command)?,
                };
                Action::Build { unit, work }
            }
        })
    }

    pub(in crate::compiler) fn reuse(
        runner: &BuildRunner<'_, '_>,
        index: UnitIndex,
        work: Work,
        repair: Option<UnitStoragePublisher>,
    ) -> Job {
        assert!(runner.locks.is_readable(index));
        let unit = ValidatedUnit {
            identity: runner.locks.identity(index),
            index,
            work,
            repair,
        };
        Job {
            action: Action::Reuse { unit },
        }
    }
}

impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Job {{ ... }}")
    }
}

/// Indication of the freshness of a package.
///
/// A fresh package does not necessarily need to be rebuilt (unless a dependency
/// was also rebuilt), and a dirty package must always be rebuilt.
#[derive(Debug, Clone)]
pub enum Freshness {
    Fresh,
    Dirty(DirtyReason),
}

impl Freshness {
    pub fn is_dirty(&self) -> bool {
        matches!(self, Freshness::Dirty(_))
    }

    pub fn is_fresh(&self) -> bool {
        matches!(self, Freshness::Fresh)
    }
}
