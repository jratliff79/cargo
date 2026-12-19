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

fn available_slots(limit: usize, occupied: usize, keys: usize) -> usize {
    let slots = limit
        .saturating_sub(occupied)
        .saturating_sub(keys)
        .saturating_sub(TRANSIENT_RESERVE);
    if keys == 0 {
        // Keep the implicit worker when no keys were reserved up front.
        // A supported key discovered by a probe must still fit the budget.
        slots.max(DESCRIPTORS_PER_WORKER)
    } else {
        slots
    }
}

// At most one writer per key can run, even with a borrowed jobserver.
// This bound does not apply on a retry without unit locks.
#[cfg(target_os = "linux")]
fn can_use_open_count(limit: usize, count: usize, keys: usize) -> bool {
    keys != 0 && worker_capacity(available_slots(limit, count, keys)) >= keys
}

/// Linux only allocates new descriptors numbered below the soft limit.
/// A parent can pass down open files above a subsequently lowered limit.
#[cfg(target_os = "linux")]
fn occupied_descriptors(limit: usize, keys: usize) -> Option<usize> {
    let path = "/proc/self/fd";
    // Recent Linux kernels report the open count directly. It includes
    // inherited descriptors above the limit, so use it as an upper bound.
    let upper = std::fs::metadata(path)
        .ok()
        .and_then(|stat| usize::try_from(stat.len()).ok())
        .filter(|&count| count != 0);
    if let Some(count) = upper.filter(|&count| can_use_open_count(limit, count, keys)) {
        return Some(count);
    }

    // Refine a binding estimate or handle older kernels. Only accept a
    // complete scan. The iterator itself occupies one slot until it drops.
    let Ok(entries) = std::fs::read_dir(path) else {
        return upper;
    };
    let names = entries.map(|entry| entry.map(|entry| entry.file_name()));
    occupied_slots(limit, names).or(upper)
}

#[cfg(target_os = "linux")]
fn occupied_slots(
    limit: usize,
    entries: impl Iterator<Item = std::io::Result<std::ffi::OsString>>,
) -> Option<usize> {
    let mut occupied = 0usize;
    for entry in entries {
        let fd = entry.ok()?.to_str()?.parse::<usize>().ok()?;
        if fd < limit {
            occupied = occupied.saturating_add(1);
        }
    }
    // Even an otherwise empty process must see the iterator itself.
    occupied.checked_sub(1)
}

/// A Unix spawn can hold both ends of two pipes, a null stdin, both
/// ends of the exec handshake and a response file. Launches can overlap
/// on every worker. Allow them to use half the transient reserve, keeping
/// the rest available for the scheduler and other temporary files.
pub(super) fn worker_capacity(slots: usize) -> usize {
    let running = slots / DESCRIPTORS_PER_WORKER;
    let launching = slots.saturating_add(TRANSIENT_RESERVE / 2) / 8;
    running.min(launching)
}

/// Count descriptor slots available to workers after reserving unit locks and transient opens.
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
    #[cfg(target_os = "linux")]
    let count = occupied_descriptors(limit, keys);
    #[cfg(not(target_os = "linux"))]
    let count = None;
    Some(worker_slots_for_limit(limit, count, keys, layouts))
}

fn worker_slots_for_limit(
    limit: usize,
    count: Option<usize>,
    keys: usize,
    layouts: usize,
) -> usize {
    // Without procfs, allow three descriptors per layout plus streams and
    // the jobserver pipes. The reactive check handles unexpected exhaustion.
    let occupied = count.unwrap_or_else(|| layouts.saturating_mul(3).saturating_add(5));
    let slots = available_slots(limit, occupied, keys);
    tracing::debug!(
        keys,
        occupied,
        reserve = TRANSIENT_RESERVE,
        limit,
        base_workers = worker_capacity(slots),
        "unit lock descriptor budget"
    );
    slots
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::compiler::inspection::UnitKeys;
    use crate::compiler::locking::UnitLocks;

    #[cfg(target_os = "linux")]
    #[test]
    fn descriptor_budget_counts_high_fds_only_with_slack() {
        let limit = 9 + TRANSIENT_RESERVE + 6 * (1 + 8) - 16;
        assert!(can_use_open_count(limit, 9, 6));
        assert!(!can_use_open_count(limit, 10, 6));
        assert!(!can_use_open_count(limit, 9, 0));
    }

    #[test]
    fn descriptor_budget_counts_physical_keys_once() {
        let keys = UnitKeys::from_paths(["doc", "doc", "other"].into_iter().map(PathBuf::from));
        let occupied = 9;
        let minimum = occupied + keys.len() + TRANSIENT_RESERVE + DESCRIPTORS_PER_WORKER;
        assert_eq!(keys.len(), 2);
        let workers = |limit| {
            UnitLocks {
                worker_slots: Some(available_slots(limit, occupied, keys.len())),
                ..Default::default()
            }
            .worker_limit(0)
        };
        assert_eq!(workers(minimum - 1), 0);
        assert_eq!(workers(minimum), 1);
        assert_eq!(workers(minimum + DESCRIPTORS_PER_WORKER - 1), 1);
        assert_eq!(workers(minimum + DESCRIPTORS_PER_WORKER), 2);
        assert_eq!(available_slots(usize::MAX, usize::MAX, usize::MAX), 0);
    }

    #[test]
    fn descriptor_budget_estimates_recovery_without_procfs() {
        assert_eq!(worker_slots_for_limit(64, None, 0, 1), 24);
        assert_eq!(worker_slots_for_limit(64, None, 0, 2), 21);
        assert_eq!(worker_slots_for_limit(64, Some(10), 0, 2), 22);
        assert_eq!(
            worker_slots_for_limit(32, None, 0, 2),
            DESCRIPTORS_PER_WORKER
        );
    }

    #[test]
    fn descriptor_budget_keeps_recovery_runnable() {
        let workers = |limit, keys| {
            UnitLocks {
                worker_slots: Some(available_slots(limit, 9, keys)),
                ..Default::default()
            }
            .worker_limit(0)
        };
        assert_eq!(workers(64, 20), 0);
        assert_eq!(workers(64, 0), 4);
        assert_eq!(workers(65, 0), 5);
        assert_eq!(workers(3, 0), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn occupied_slots_exclude_the_observer_and_inherited_high_descriptors() {
        // The process inherited 64 and 100, and the iterator opened 3.
        let entries = ["0", "1", "2", "3", "7", "64", "100"]
            .into_iter()
            .map(|name| Ok(name.into()));
        assert_eq!(occupied_slots(64, entries), Some(4));
        assert_eq!(occupied_slots(64, std::iter::empty()), None);
        let above_limit = ["64", "100"].into_iter().map(|name| Ok(name.into()));
        assert_eq!(occupied_slots(64, above_limit), None);
        let partial = [Ok("0".into()), Err(std::io::Error::other("read failed"))];
        assert_eq!(occupied_slots(64, partial.into_iter()), None);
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
}
