//! File descriptor reservations for unit locks and concurrent workers.

use crate::compiler::layout::{BuildDirAccess, Layout};
use crate::util::flock::UnitProbe;

/// Descriptor space left for workers after reserving room for unit locks.
pub(in crate::compiler) enum GuardBudget {
    Unlimited,
    Reserved { slots: usize },
    ByProbe { slots: usize },
}

impl GuardBudget {
    /// A busy key may need a guard later. A skipped key never retains one.
    pub(super) fn account(&mut self, probe: &UnitProbe) -> bool {
        if let Self::ByProbe { slots } = self
            && !matches!(probe, UnitProbe::Skipped)
        {
            *slots = slots.saturating_sub(1);
            return *slots >= DESCRIPTORS_PER_WORKER;
        }
        true
    }

    pub(in crate::compiler) fn for_layouts<'a>(
        keys: usize,
        layouts: impl Iterator<Item = &'a Layout>,
    ) -> Self {
        // If a layout skips locking, any subset of its unit directories
        // might still support locks. Charge those keys as we discover them.
        let mut count = 0;
        let mut reserve = keys;
        for layout in layouts {
            count += 1;
            if matches!(layout.build_dir().access(), BuildDirAccess::Skipped { .. }) {
                reserve = 0;
            }
        }
        match worker_slots(reserve, count) {
            None => Self::Unlimited,
            Some(slots) if reserve == keys => Self::Reserved { slots },
            Some(slots) => Self::ByProbe { slots },
        }
    }

    pub(super) fn slots(&self) -> Option<usize> {
        match self {
            Self::Unlimited => None,
            Self::Reserved { slots } | Self::ByProbe { slots } => Some(*slots),
        }
    }
}

// Allow for stdout, stderr, a response file and a diagnostic cache.
pub(super) const DESCRIPTORS_PER_WORKER: usize = 4;
const TRANSIENT_RESERVE: usize = 32;

/// A Unix spawn can hold both ends of two pipes, a null stdin, both
/// ends of the exec handshake and a response file. Launches can overlap
/// on every worker. Allow them to use half the transient reserve, keeping
/// the rest available for the scheduler and other temporary files.
pub(super) fn worker_capacity(slots: usize) -> usize {
    let running = slots / DESCRIPTORS_PER_WORKER;
    let launching = slots.saturating_add(TRANSIENT_RESERVE / 2) / 8;
    running.min(launching)
}

/// Reserve space for Cargo's transient opens and each concurrent command.
/// Unknown limits rely on reactive process-local exhaustion handling.
pub(super) fn worker_slots(keys: usize, layouts: usize) -> Option<usize> {
    #[cfg(unix)]
    let limit = {
        let mut limit = std::mem::MaybeUninit::uninit();
        // SAFETY: getrlimit initializes the output on success.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } != 0 {
            return None;
        }
        let soft = unsafe { limit.assume_init() }.rlim_cur;
        if soft == libc::RLIM_INFINITY {
            return None;
        }
        usize::try_from(soft).ok()?
    };
    #[cfg(not(unix))]
    let limit = None::<usize>?;
    // Include the iterator itself for a conservative estimate. Without procfs,
    // allow three descriptors per layout plus streams and jobserver pipes.
    let occupied = if cfg!(target_os = "linux") {
        std::fs::read_dir("/proc/self/fd").ok().map(Iterator::count)
    } else {
        None
    }
    .unwrap_or_else(|| layouts.saturating_mul(3).saturating_add(5));
    let slots = limit
        .saturating_sub(occupied)
        .saturating_sub(keys)
        .saturating_sub(TRANSIENT_RESERVE);
    let slots = if keys == 0 {
        slots.max(DESCRIPTORS_PER_WORKER)
    } else {
        slots
    };
    tracing::debug!(
        keys,
        occupied,
        reserve = TRANSIENT_RESERVE,
        limit,
        workers = worker_capacity(slots),
        "unit lock descriptor budget"
    );
    Some(slots)
}

#[test]
fn worker_capacity_reserves_overlapping_launches() {
    // The steady budget would let 24 workers start on 96 slots,
    // exceeding the limit while their exec handshakes overlap.
    assert_eq!(worker_capacity(96), 14);
    for slots in 0..512 {
        let workers = worker_capacity(slots);
        assert!(workers * 4 <= slots);
        assert!(workers * 8 + 16 <= slots + TRANSIENT_RESERVE);
    }
}
