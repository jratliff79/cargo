//! Build analysis counts each registered unit once, even after a retry.

use cargo_util::collections::IndexMap;

use super::DirtyReason;
use crate::compiler::UnitIndex;
use crate::util::log_message::{FingerprintStatus, LogMessage};
use crate::util::logger::BuildLogger;

/// An admitted command must be reported before its start event. Other
/// decisions can still change if the build needs directory exclusion.
pub(in crate::compiler) struct FingerprintLog<'a> {
    logger: &'a BuildLogger,
    decisions: IndexMap<UnitIndex, Decision>,
}

enum Decision {
    Planned { reason: Option<DirtyReason> },
    Reported,
}

impl<'a> FingerprintLog<'a> {
    pub(in crate::compiler) fn command(&mut self, index: UnitIndex) {
        let decision = self.decisions.get_mut(&index).unwrap();
        if let Decision::Planned { reason } = decision {
            emit(self.logger, index, reason.take());
            *decision = Decision::Reported;
        }
    }

    /// Include units whose dependencies failed before they could run.
    pub(in crate::compiler) fn finish(&mut self) {
        for (index, decision) in self.decisions.drain(..) {
            if let Decision::Planned { reason } = decision {
                emit(self.logger, index, reason);
            }
        }
    }

    pub(in crate::compiler) fn new(logger: &'a BuildLogger) -> Self {
        Self {
            logger,
            decisions: IndexMap::default(),
        }
    }

    pub(super) fn plan(&mut self, index: UnitIndex, reason: Option<&DirtyReason>) {
        // Preserve the original reason for a command that ran before a
        // retry, even when the same unit is now fresh.
        let decision = self
            .decisions
            .entry(index)
            .or_insert(Decision::Planned { reason: None });
        if let Decision::Planned { reason: planned } = decision {
            *planned = reason.cloned();
        }
    }

    pub(in crate::compiler) fn reused(&mut self, index: UnitIndex) {
        self.plan(index, None);
    }
}

impl Drop for FingerprintLog<'_> {
    fn drop(&mut self) {
        // Planning can fail before the queue gets a chance to finish.
        self.finish();
    }
}

pub(super) fn emit(logger: &BuildLogger, index: UnitIndex, reason: Option<DirtyReason>) {
    let mut cause = None;
    let status = match reason {
        Some(reason) if reason.is_fresh_build() => FingerprintStatus::New,
        Some(reason) => {
            cause = Some(reason);
            FingerprintStatus::Dirty
        }
        None => FingerprintStatus::Fresh,
    };
    logger.log(LogMessage::UnitFingerprint {
        index,
        status,
        cause,
    });
}
