//! External unit locks have no local completion event. Retry just one job
//! per physical key, without postponing it when another job joins the wait.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use cargo_util::collections::HashMap;

use super::{PROBES_PER_TURN, UnitAccess};
use crate::compiler::inspection::LockKey;

#[derive(Clone, Copy)]
pub(super) enum Activity {
    Idle,
    Working,
}

impl Activity {
    fn next_delay(self, keys: usize, delay: Duration) -> Duration {
        // Two builds following the same dependency chain often alternate
        // on just one or two locks. Back off gradually for those short waits.
        let next = if keys <= 2 {
            delay + Duration::from_micros(500)
        } else {
            2 * delay
        };
        // Each key costs one probe per interval. Allow longer intervals
        // when the waiters no longer fit in a single dispatch batch.
        let cap = match self {
            _ if keys <= PROBES_PER_TURN => 10,
            Self::Idle => 16,
            Self::Working => 24,
        };
        next.min(Duration::from_millis(cap))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Blocker {
    Lock(UnitAccess),
    Worker,
}

impl Blocker {
    fn blocks_shared_access(self) -> bool {
        self == Self::Lock(UnitAccess::Write)
    }
}

struct Blocked<T> {
    jobs: Vec<T>,
    blocker: Blocker,
    delay: Duration,
}

impl<T> Blocked<T> {
    fn new(blocker: Blocker) -> Self {
        Self {
            jobs: Vec::new(),
            blocker,
            delay: Duration::ZERO,
        }
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct Deadline {
    at: Instant,
    key: LockKey,
}

pub(super) struct Waits<T> {
    blocked: HashMap<LockKey, Blocked<T>>,
    deadlines: BTreeSet<Deadline>,
    /// A shared miss can be retried as a writer as soon as a slot
    /// opens, or as a reader if the deadline comes first.
    writers: BTreeSet<Deadline>,
    /// During a final pass, retries go into `deadlines` as usual, but only
    /// keys outstanding at the start of the pass can become runnable.
    final_checks: Option<BTreeSet<Deadline>>,
    readers: usize,
}

impl<T> Waits<T> {
    /// A final pass can neither start nor finish while a key still has
    /// a representative in the ready queue.
    pub(super) fn conflict(&mut self) -> Option<LockKey> {
        if self.is_empty() || self.has_writers() || self.runnable() != 0 {
            return None;
        }
        let remaining = self.final_checks.get_or_insert_with(|| {
            tracing::trace!("checking blocked unit locks before retry");
            std::mem::take(&mut self.deadlines)
        });
        if remaining.is_empty() {
            Some(self.deadlines.first().unwrap().key)
        } else {
            None
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.next_deadline().map(|deadline| deadline.at)
    }

    pub(super) fn defer(
        &mut self,
        key: LockKey,
        blocker: UnitAccess,
        activity: Activity,
        now: Instant,
    ) -> &mut Vec<T> {
        self.park(key, Blocker::Lock(blocker), activity, now)
    }

    pub(super) fn defer_writer(&mut self, key: LockKey, job: T, now: Instant) {
        self.progress();
        self.park(key, Blocker::Worker, Activity::Working, now)
            .push(job);
    }

    pub(super) fn has_readers(&self) -> bool {
        self.readers != 0
    }

    pub(super) fn has_writers(&self) -> bool {
        !self.writers.is_empty()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.blocked.is_empty()
    }

    pub(super) fn jobs(&mut self, key: LockKey) -> Option<&mut Vec<T>> {
        self.blocked.get_mut(&key).map(|wait| &mut wait.jobs)
    }

    pub(super) fn new() -> Self {
        Self {
            blocked: HashMap::default(),
            deadlines: BTreeSet::new(),
            writers: BTreeSet::new(),
            final_checks: None,
            readers: 0,
        }
    }

    fn next_deadline(&self) -> Option<&Deadline> {
        self.deadlines
            .first()
            .into_iter()
            .chain(self.writers.first())
            .min()
    }

    fn park(
        &mut self,
        key: LockKey,
        blocker: Blocker,
        activity: Activity,
        now: Instant,
    ) -> &mut Vec<T> {
        let keys = self.blocked.len();
        let wait = self
            .blocked
            .entry(key)
            .or_insert_with(|| Blocked::new(blocker));
        if !wait.delay.is_zero() && wait.blocker == Blocker::Lock(UnitAccess::Read) {
            self.readers -= 1;
        }
        self.readers += usize::from(blocker == Blocker::Lock(UnitAccess::Read));
        // A worker wait follows a successful shared probe. Alternating
        // between that wait and a failed writer probe need not mean
        // another build has made progress.
        if wait.delay.is_zero()
            || wait.blocker.blocks_shared_access() != blocker.blocks_shared_access()
        {
            // Peers contending on the same keys need not wake in lockstep.
            let jitter = std::process::id().wrapping_mul(619) % 1000;
            wait.delay = Duration::from_micros(2000 + u64::from(jitter));
        } else {
            wait.delay = activity.next_delay(keys, wait.delay);
        }
        wait.blocker = blocker;
        let deadlines = match blocker {
            Blocker::Lock(_) => &mut self.deadlines,
            Blocker::Worker => &mut self.writers,
        };
        deadlines.insert(Deadline {
            at: now + wait.delay,
            key,
        });
        &mut wait.jobs
    }

    /// The caller must either defer the key again or release its siblings.
    pub(super) fn pop_due(&mut self, now: Instant) -> Option<T> {
        let deadline = if let Some(remaining) = &mut self.final_checks {
            remaining.pop_first()?
        } else {
            let first = self.next_deadline()?;
            if first.at > now {
                return None;
            }
            if self.writers.first() == Some(first) {
                return self.pop_writer();
            }
            self.deadlines.pop_first().unwrap()
        };
        Some(self.pop_job(deadline.key))
    }

    fn pop_job(&mut self, key: LockKey) -> T {
        let wait = self.blocked.get_mut(&key).unwrap();
        wait.jobs.pop().unwrap()
    }

    pub(super) fn pop_writer(&mut self) -> Option<T> {
        let deadline = self.writers.pop_first()?;
        Some(self.pop_job(deadline.key))
    }

    pub(super) fn progress(&mut self) {
        if let Some(mut remaining) = self.final_checks.take() {
            self.deadlines.append(&mut remaining);
        }
    }

    pub(super) fn release(&mut self, key: LockKey) -> Vec<T> {
        // Even a failed admission can remove the last reader. Resume
        // normal polling of the other keys if the build keeps going.
        self.progress();
        let wait = self.blocked.remove(&key).unwrap();
        self.readers -= usize::from(wait.blocker == Blocker::Lock(UnitAccess::Read));
        wait.jobs
    }

    /// The representative is already runnable. Siblings wait for
    /// that job's first admission without scheduling a second probe.
    pub(super) fn reserve(&mut self, key: LockKey) {
        let previous = self.blocked.insert(key, Blocked::new(Blocker::Worker));
        assert!(previous.is_none());
    }

    /// A key has either a deadline or exactly one representative in the
    /// ready queue, which might be waiting for a jobserver token.
    pub(super) fn runnable(&self) -> usize {
        self.blocked.len()
            - self.deadlines.len()
            - self.writers.len()
            - self.final_checks.as_ref().map_or(0, BTreeSet::len)
    }
}

#[cfg(test)]
mod tests {
    use super::Activity::{Idle, Working};
    use super::UnitAccess::{Read, Write};
    use super::*;

    #[test]
    fn a_shared_miss_waits_for_a_slot_or_a_new_publication() {
        let mut waits = Waits::new();
        let now = Instant::now();
        let key = LockKey(1);
        waits.defer(key, Read, Working, now).push(1);
        let now = waits.deadline().unwrap();
        assert_eq!(waits.pop_due(now), Some(1));
        waits.defer_writer(key, 1, now);
        assert!(!waits.has_readers());
        assert!(waits.has_writers());
        assert_eq!(waits.runnable(), 0);
        assert_eq!(waits.conflict(), None);
        assert_eq!(waits.pop_due(now), None);

        let tick = waits.deadline().unwrap();
        waits.defer(LockKey(2), Write, Working, tick).push(2);
        assert_eq!(waits.pop_due(tick), Some(1));
        assert!(!waits.has_writers());
        waits.defer_writer(key, 1, tick);
        assert_eq!(waits.pop_writer(), Some(1));
        assert_eq!(waits.runnable(), 1);
        assert!(waits.release(key).is_empty());
        assert_eq!(waits.pop_due(waits.deadline().unwrap()), Some(2));
        assert!(waits.release(LockKey(2)).is_empty());
        assert_eq!(waits.deadline(), None);
    }

    #[test]
    fn backoff_survives_worker_waits_between_writer_probes() {
        let mut waits = Waits::new();
        let mut now = Instant::now();
        let key = LockKey(0);
        for _ in 0..20 {
            waits.defer(key, Read, Working, now).push(0);
            assert!(waits.has_readers());
            now = waits.deadline().unwrap();
            assert_eq!(waits.pop_due(now), Some(0));
            waits.defer_writer(key, 0, now);
            assert!(!waits.has_readers());
            assert_eq!(waits.pop_writer(), Some(0));
        }
        waits.defer(key, Read, Working, now).push(0);
        assert_eq!(waits.deadline().unwrap() - now, Duration::from_millis(10));
        now = waits.deadline().unwrap();
        assert_eq!(waits.pop_due(now), Some(0));
        waits.defer(key, Write, Working, now).push(0);
        assert!(!waits.has_readers());
        assert!(waits.deadline().unwrap() - now < Duration::from_millis(3));
    }

    #[test]
    fn backoff_tracks_activity_and_conflicting_access() {
        let mut waits = Waits::new();
        let mut now = Instant::now();
        let mut delay = Duration::ZERO;
        for _ in 0..20 {
            waits.defer(LockKey(0), Write, Working, now).push(0);
            let next = waits.deadline().unwrap();
            if delay == Duration::ZERO {
                assert!(
                    (Duration::from_millis(2)..Duration::from_millis(3)).contains(&(next - now))
                );
            } else {
                assert_eq!(
                    next - now,
                    (delay + Duration::from_micros(500)).min(Duration::from_millis(10))
                );
            }
            delay = next - now;
            assert_eq!(waits.pop_due(now), None);
            now = next;
            assert_eq!(waits.pop_due(now), Some(0));
        }
        assert_eq!(delay, Duration::from_millis(10));
        waits.defer(LockKey(0), Write, Idle, now).push(0);
        assert_eq!(waits.deadline().unwrap() - now, Duration::from_millis(10));
        now = waits.deadline().unwrap();
        assert_eq!(waits.pop_due(now), Some(0));
        assert!(!waits.has_readers());
        for blocker in [Read, Write] {
            waits.defer(LockKey(0), blocker, Idle, now).push(0);
            let next = waits.deadline().unwrap();
            assert!(next - now < Duration::from_millis(3));
            now = next;
            assert_eq!(waits.pop_due(now), Some(0));
            assert_eq!(waits.has_readers(), blocker == Read);
        }
        assert!(waits.release(LockKey(0)).is_empty());
        assert!(!waits.has_readers());
    }

    #[test]
    fn conflict_waits_for_the_outstanding_representative() {
        let mut waits = Waits::new();
        let now = Instant::now();
        assert_eq!(waits.conflict(), None);
        waits.defer(LockKey(0), Read, Idle, now).push(0);
        let due = waits.deadline().unwrap();
        assert_eq!(waits.pop_due(due), Some(0));
        assert_eq!(waits.conflict(), None);
        waits.defer(LockKey(0), Read, Idle, due).push(0);
        assert_eq!(waits.conflict(), None);
        assert_eq!(waits.pop_due(due), Some(0));
        assert_eq!(waits.conflict(), None);
        waits.defer(LockKey(0), Read, Idle, due).push(0);
        assert_eq!(waits.conflict(), Some(LockKey(0)));
    }

    #[test]
    fn delay_cap_tracks_the_number_of_blocked_keys() {
        for activity in [Idle, Working] {
            for keys in [2, 3, PROBES_PER_TURN, PROBES_PER_TURN + 1] {
                let mut waits = Waits::new();
                let mut now = Instant::now();
                let mut delay = Duration::ZERO;
                for round in 0..20 {
                    for key in 0..keys {
                        waits.defer(LockKey(key), Write, activity, now).push(key);
                    }
                    let next = waits.deadline().unwrap();
                    if round == 1 {
                        let expected = if keys == 2 {
                            delay + Duration::from_micros(500)
                        } else {
                            delay * 2
                        };
                        assert_eq!(next - now, expected);
                    }
                    delay = next - now;
                    now = next;
                    for key in 0..keys {
                        assert_eq!(waits.pop_due(now), Some(key));
                    }
                }
                let expected = match activity {
                    _ if keys <= PROBES_PER_TURN => 10,
                    Idle => 16,
                    Working => 24,
                };
                assert_eq!(delay, Duration::from_millis(expected));
            }
        }
    }

    #[test]
    fn failed_reader_admission_resumes_writer_probes() {
        let mut waits = Waits::new();
        let now = Instant::now();
        waits.defer(LockKey(0), Read, Idle, now).push(0);
        waits.defer(LockKey(1), Write, Idle, now).push(1);
        assert_eq!(waits.conflict(), None);
        assert_eq!(waits.pop_due(now), Some(0));
        assert_eq!(waits.pop_due(now), Some(1));
        waits.release(LockKey(0));
        assert!(!waits.has_readers());
        waits.defer(LockKey(1), Write, Idle, now).push(1);
        assert_eq!(waits.pop_due(waits.deadline().unwrap()), Some(1));
        waits.release(LockKey(1));
        assert!(waits.is_empty());
    }

    #[test]
    fn final_check_is_once_per_key_until_progress() {
        let mut waits = Waits::new();
        let now = Instant::now();
        for key in 0..32 {
            waits.defer(LockKey(key), Write, Idle, now).push(key);
        }
        assert_eq!(waits.conflict(), None);
        for key in 0..32 {
            assert_eq!(waits.pop_due(now), Some(key));
            waits.defer(LockKey(key), Read, Idle, now).push(key);
        }
        assert_eq!(waits.pop_due(now), None);
        assert_eq!(waits.conflict(), Some(LockKey(0)));

        waits.progress();
        assert_eq!(waits.conflict(), None);
        assert_eq!(waits.pop_due(now), Some(0));
        waits.release(LockKey(0));
        assert_eq!(waits.pop_due(now), None);
        let due = waits.deadline().unwrap();
        for key in 1..32 {
            assert_eq!(waits.pop_due(due), Some(key));
            waits.release(LockKey(key));
        }
        assert!(waits.is_empty());
        assert_eq!(waits.deadline(), None);
    }

    #[test]
    fn new_waiters_do_not_postpone_older_deadlines() {
        let mut waits = Waits::new();
        let start = Instant::now();
        waits.defer(LockKey(0), Write, Idle, start).push(0);
        let first = waits.deadline().unwrap();
        for key in 1..256 {
            let now = start + Duration::from_micros(key * 5);
            waits
                .defer(LockKey(key as usize), Write, Idle, now)
                .push(key);
            waits.jobs(LockKey(0)).unwrap().insert(0, key);
            assert_eq!(waits.pop_due(now), None);
        }
        assert_eq!(waits.deadlines.len(), 256);
        assert_eq!(waits.runnable(), 0);
        assert_eq!(waits.pop_due(first), Some(0));
        assert_eq!(waits.runnable(), 1);
        assert_eq!(waits.pop_due(first), None);
        assert_eq!(waits.release(LockKey(0)).len(), 255);
        assert_eq!(waits.runnable(), 0);

        // Even when a whole batch is overdue, a repeated miss goes
        // behind all the other due keys.
        let later = first + Duration::from_millis(10);
        for key in 1..256 {
            assert_eq!(waits.pop_due(later), Some(key));
            waits
                .defer(LockKey(key as usize), Write, Idle, later)
                .push(key);
        }
        assert_eq!(waits.pop_due(later), None);
        assert_eq!(waits.deadlines.len(), 255);
    }
}
