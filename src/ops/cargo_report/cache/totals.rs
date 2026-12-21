//! Additive counters apply equally to a single job, a run and a group.
//! Peak memory is a maximum across individual child processes.

use std::collections::BTreeMap;

use serde::Serialize;

use super::{Decision, UnitRecord, label};

macro_rules! counters {
    ($($field:ident: $ty:ty),* $(,)?) => {
        #[derive(Default, Serialize)]
        pub(super) struct Totals {
            $(pub(super) $field: $ty,)*
            pub(super) peak_rss: u64,
            pub(super) publications: BTreeMap<String, usize>,
            pub(super) transfers: BTreeMap<String, u128>,
        }

        impl Totals {
            pub(super) fn add(&mut self, other: &Self) {
                $(self.$field += other.$field;)*
                self.peak_rss = self.peak_rss.max(other.peak_rss);
                for (key, count) in &other.publications {
                    *self.publications.entry(key.clone()).or_default() += count;
                }
                for (key, count) in &other.transfers {
                    *self.transfers.entry(key.clone()).or_default() += count;
                }
            }
        }
    }
}

counters! {
    runs: usize,
    failed_runs: usize,
    dropped: u128,
    elapsed_us: u128,
    fresh: usize,
    installed: usize,
    skipped_prerequisites: usize,
    misses: usize,
    bypassed: usize,
    undecided: usize,
    failed_jobs: usize,
    imported: usize,
    other_worktree: usize,
    waited_installs: usize,
    job_us: u128,
    decision_us: u128,
    request_us: u128,
    command_us: u128,
    restore_us: u128,
    record_us: u128,
    lease_wait_us: u128,
    restored_bytes: u128,
    cpu_us: u128,
    cpu_user_us: u128,
    cpu_system_us: u128,
    cpu_samples: usize,
    matched_cpu_jobs:usize,
    estimated_gross_cpu_us:u128,
    rss_samples: usize,
    source_hits: usize,
    source_misses: usize,
    source_bytes: u128,
    source_captures: usize,
    capture_failures: usize,
    captured_bytes: u128,
    bytes_read: u128,
    bytes_written: u128,
    retries: u128,
    flush_us: u128,
    incomplete_flushes: usize,
    pending: u128,
    unqueued: u128,
}

impl Totals {
    pub(super) fn unit(unit: &UnitRecord) -> Self {
        let mut totals = Self {
            failed_jobs: usize::from(!unit.success),
            job_us: unit.job_us.into(),
            decision_us: unit.decision_us.into(),
            request_us: unit.request_us.into(),
            command_us: unit.command_us.into(),
            restore_us: unit.restore_us.into(),
            record_us: unit.record_us.into(),
            lease_wait_us: unit.lease_wait_us.into(),
            peak_rss: unit.peak_rss.unwrap_or_default(),
            rss_samples: usize::from(unit.peak_rss.is_some()),
            ..Self::default()
        };
        match unit.decision {
            Decision::Fresh => totals.fresh = 1,
            Decision::Installed => {
                totals.installed = 1;
                totals.restored_bytes = unit.restored_bytes.into();
                totals.waited_installs = usize::from(unit.lease_wait_us > 0);
            }
            Decision::Miss(_) => totals.misses = 1,
            Decision::Bypass(_) => totals.bypassed = 1,
            Decision::Undecided => totals.undecided = 1,
        }
        if let (Some(user), Some(system)) = (unit.cpu_user_us, unit.cpu_system_us) {
            totals.cpu_samples = 1;
            totals.cpu_user_us = user.into();
            totals.cpu_system_us = system.into();
            totals.cpu_us = totals.cpu_user_us + totals.cpu_system_us;
        }
        if let Some(status) = unit.publication {
            totals.publications.insert(label(status), 1);
        }
        totals
    }

    pub(super) fn transfer(
        &mut self,
        summary: Option<serde_json::Value>,
        pending: usize,
        unqueued: usize,
        flush_us: u64,
    ) {
        self.pending += pending as u128;
        self.unqueued += unqueued as u128;
        self.flush_us += u128::from(flush_us);
        let Some(summary) = summary else {
            self.incomplete_flushes += 1;
            return;
        };
        let count = |key: &str| u128::from(summary[key].as_u64().unwrap_or_default());
        self.bytes_read += count("bytes_read");
        self.bytes_written += count("bytes_written");
        self.retries += count("retries");
        // Allow only known counter names through to shared reports.
        for key in [
            "offered",
            "batches",
            "started",
            "empty",
            "filtered",
            "already_local",
            "incomplete",
            "failed_reads",
            "retired",
            "prefetched",
            "misses",
            "unavailable",
            "invalid",
            "rejected",
            "exhausted",
            "deadlines",
            "transient",
            "cancelled",
            "conflicts",
            "index_reads",
            "index_writes",
            "blob_reads",
            "blob_writes",
            "reused_uploads",
            "uploads",
            "obsolete",
        ] {
            *self.transfers.entry(key.to_owned()).or_default() += count(key);
        }
    }
}
