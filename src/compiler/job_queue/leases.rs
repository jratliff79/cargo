//! A contender is a pending command, never a suspended worker. It has no
//! reservation, token, or lease. The ordinary dispatch loop wakes it on a
//! timer and repeats peer reuse before considering another lease probe.
//! A wake transfers the command back to the ready queue. No resume message
//! can outlive the attempt. On cancellation, discard only pending commands.
//! Active workers keep their original tokens and leases until completion,
//! so even a panicking worker can report its terminal event during drain.

use std::collections::BTreeMap;
use std::fs::File;
use std::time::{Duration, Instant};

use cargo_util::collections::HashMap;

use super::{BuildRunner, JobId, Pending, UnitIndex, WaitRole, lease};
use crate::compiler::locking::AdmissionProbe;

const MAX_WAIT: Duration = Duration::from_secs(10);
const MAX_DELAY: Duration = Duration::from_millis(80);

pub(super) struct Wait {
    hint: Option<lease::Hint>,
    pub(super) start: Instant,
    delay: Duration,
}

impl Wait {
    fn expired(&self, now: Instant) -> bool {
        now >= self.start + MAX_WAIT
    }

    fn next(&mut self, now: Instant) -> Instant {
        let next = (now + self.delay).min(self.start + MAX_WAIT);
        self.delay = (2 * self.delay).min(MAX_DELAY);
        next
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Wake {
    at: Instant,
    index: UnitIndex,
}

#[derive(Default)]
pub(super) struct Leases {
    waiting: BTreeMap<Wake, Pending>,
    pub(super) owners: HashMap<JobId, File>,
}

impl Leases {
    pub(super) fn probe(
        &self,
        runner: &BuildRunner<'_, '_>,
        job: &Pending,
        index: UnitIndex,
        workers: usize,
    ) -> lease::Probe {
        // Local output conflicts were checked first. Unrelated active
        // commands can finish without this job. Don't wait with a guard
        // on this physical key or delay its representative or recovery.
        // Reserve the extra descriptor so a new owner can still run.
        if runner.unit_cache.is_none()
            || job.wait_role != WaitRole::Independent
            || runner.locks.holds_guard(index)
            || runner.locks.must_rebuild(index)
            || workers >= runner.locks.worker_limit(self.owners.len() + 1)
        {
            return lease::Probe::Proceed;
        }
        if job
            .lease_wait
            .as_ref()
            .is_some_and(|wait| wait.expired(Instant::now()))
        {
            tracing::debug!(?index, "build cache lease wait expired");
            return lease::Probe::Proceed;
        }
        let hint = job.lease_wait.as_ref().and_then(|wait| wait.hint);
        let probe = lease::probe(runner, &job.unit, hint);
        if !matches!(probe, lease::Probe::Busy(_))
            && let Some(wait) = &job.lease_wait
        {
            tracing::debug!(?index, elapsed = ?wait.start.elapsed(), "finished waiting for build cache lease");
        }
        probe
    }

    pub(super) fn cancel_waits(&mut self) {
        if !self.waiting.is_empty() {
            tracing::debug!(count = self.waiting.len(), "cancelling build cache waits");
            self.waiting.clear();
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.waiting.first_key_value().map(|(key, _)| key.at)
    }

    /// A single short deferral before ordinary admission. A retry can
    /// still contend for a lease, with an independent deadline.
    pub(super) fn yield_to_reader(&mut self, mut job: Pending, index: UnitIndex) {
        tracing::trace!(?index, "yielding to an active storage lookup");
        let wake = Wake {
            at: Instant::now() + Duration::from_millis(5),
            index,
        };
        job.probe = AdmissionProbe::Retry;
        assert!(self.waiting.insert(wake, job).is_none());
    }

    pub(super) fn park(&mut self, mut job: Pending, index: UnitIndex, hint: lease::Hint) {
        let now = Instant::now();
        let wait = job.lease_wait.get_or_insert_with(|| {
            tracing::debug!(?index, "waiting for build cache lease");
            Wait {
                hint: None,
                start: now,
                delay: Duration::from_millis(5),
            }
        });
        wait.hint = Some(hint);
        let wake = Wake {
            at: wait.next(now),
            index,
        };
        job.probe = AdmissionProbe::Retry;
        assert!(self.waiting.insert(wake, job).is_none());
    }

    pub(super) fn due(&mut self, now: Instant) -> Option<Pending> {
        if self.deadline()? > now {
            return None;
        }
        self.waiting.pop_first().map(|(_, job)| job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_respect_original_deadline() {
        let start = Instant::now();
        let mut wait = Wait {
            hint: None,
            start,
            delay: Duration::from_millis(5),
        };
        let mut now = start;
        let mut polls = 0;
        while !wait.expired(now) {
            now = wait.next(now);
            polls += 1;
        }
        assert_eq!(now, start + MAX_WAIT);
        assert!(polls < 150);
    }
}
