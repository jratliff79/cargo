//! One decision per dispatched job. Speculative reads and lease probes are
//! deliberately outside this measurement.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::super::{
    analysis::{Event, Sink, UnitRecord, micros},
    keys::ContentHash,
};
use cargo_util::ExecStats;
use serde::{Deserialize, Serialize};

use super::{BuildRunner, Bypass, Unit, UnitIndex, macros::Withheld};

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "kebab-case")]
pub(crate) enum Decision {
    Fresh,
    Bypass(Bypass),
    Miss(Miss),
    Installed,
    Undecided,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Miss {
    Pipelined,
    NoMatch,
    EmptyIndex,
    RequestMismatch,
    ToolchainMismatch,
    DependencyMismatch,
    ArgumentMismatch,
    LinkerMismatch,
    SourceMismatch,
    GeneratedPathMismatch,
    EnvironmentMismatch,
    ManifestUnavailable,
    ChangedInputs,
    /// The macros of a restored result expand differently in a rebuild.
    RebuildDiffers,
    StageError,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PublicationStatus {
    Diagnostics,
    ChangedInputs,
    UnverifiedInput,
    MissingInputs,
    EnvironmentMismatch,
    OutputLayout,
    EmbeddedPath,
    MacroInputs,
    UnsupportedScript,
    PipelineInputs,
    Deferred,
    Abandoned,
    RecordError,
    IndexError,
    Local,
    Submitted,
    QueueError,
}

#[derive(Default, Serialize)]
pub(crate) struct Timings {
    pub(crate) request_us: Cell<u128>,
    pub(crate) restore_us: Cell<u128>,
    pub(crate) command_us: Cell<u128>,
    pub(crate) record_us: Cell<u128>,
}

pub(crate) fn timer(counter: &Cell<u128>) -> impl Drop + '_ {
    let start = Instant::now();
    std::mem::DropGuard::new((), move |()| counter.set(start.elapsed().as_micros()))
}

#[derive(Default, Serialize)]
struct Totals {
    jobs: usize,
    job_us: u128,
    decision_us: u128,
}

#[derive(Default)]
pub(super) struct Report(Mutex<BTreeMap<&'static str, Totals>>);

impl Report {
    pub(super) fn enabled() -> Option<Arc<Self>> {
        tracing::enabled!(target: "cargo::build_cache_report", tracing::Level::DEBUG)
            .then(Arc::default)
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        tracing::debug!(target: "cargo::build_cache_report", "build-cache-summary-v1 {}",
            serde_json::json!(self.0.get_mut().unwrap()));
    }
}

/// The worker and the scheduler can finish in either order. Keep the
/// worker's original timings and send a single final history record when
/// both have released their handles. Dropping a failed attempt abandons it.
pub(super) struct Deferred {
    unit: UnitIndex,
    record: OnceLock<(Sink, Box<UnitRecord>)>,
    status: OnceLock<PublicationStatus>,
}

impl Deferred {
    pub(super) fn resolve(&self, status: PublicationStatus) {
        let _ = self.status.set(status);
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        let status = self.status.take().unwrap_or(PublicationStatus::Abandoned);
        tracing::debug!(target: "cargo::build_cache_report", unit = self.unit.0, ?status,
            "completed deferred publication");
        if let Some((sink, mut record)) = self.record.take() {
            record.publication = Some(status);
            sink.send(Event::Unit(record));
        }
    }
}

pub(crate) struct Measurement {
    deferred: Cell<Option<Arc<Deferred>>>,
    report: Option<Arc<Report>>,
    observer: Option<Sink>,
    pub(crate) stats: Cell<ExecStats>,
    pub(crate) entry: Cell<Option<ContentHash>>,
    pub(crate) restored_bytes: Cell<u64>,
    pub(crate) metadata: Cell<Option<Duration>>,
    lease_wait: Duration,
    unit: u64,
    package: crate::workspace::PackageId,
    mode: crate::compiler::CompileMode,
    identity: Option<serde_json::Value>,
    start: Instant,
    decision: Cell<Option<(Decision, Duration)>>,
    pub(crate) timings: Timings,
    pub(crate) publication: Cell<Option<PublicationStatus>>,
    withheld: Cell<Option<Withheld>>,
}

impl Measurement {
    pub(super) fn defer(&self) -> Arc<Deferred> {
        let deferred = Arc::new(Deferred {
            unit: UnitIndex(self.unit),
            record: OnceLock::new(),
            status: OnceLock::new(),
        });
        self.deferred.set(Some(deferred.clone()));
        deferred
    }

    pub(crate) fn start(
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        lease_start: Option<Instant>,
    ) -> Option<Box<Self>> {
        let report = runner
            .unit_cache
            .as_ref()
            .and_then(|cache| cache.report.clone());
        let observer = runner.bcx.gctx.cache_observer().cloned();
        if report.is_none() && observer.is_none() {
            return None;
        }

        Some(Box::new(Self {
            deferred: Cell::default(),
            unit: runner.bcx.unit_to_index[unit].0,
            package: unit.pkg.package_id(),
            mode: unit.mode,
            observer,
            stats: Cell::default(),
            entry: Cell::default(),
            restored_bytes: Cell::default(),
            metadata: Cell::default(),
            lease_wait: lease_start.map_or(Duration::ZERO, |s| s.elapsed()),
            identity: report.as_ref().map(|_| {
                serde_json::json!({
                    "unit": runner.bcx.unit_to_index[unit].0,
                    "package": unit.pkg.name().as_str(),
                    "version": unit.pkg.version(),
                    "target": unit.target.name(),
                    "kind": unit.target.kind(),
                    "mode": unit.mode,
                    "test": unit.mode.is_rustc_test(),
                })
            }),
            report,
            start: Instant::now(),
            decision: Cell::new(None),
            timings: Timings::default(),
            publication: Cell::new(None),
            withheld: Cell::new(None),
        }))
    }

    pub(crate) fn withhold(&self, withheld: Withheld) {
        self.publication.set(Some(PublicationStatus::MacroInputs));
        self.withheld.set(Some(withheld));
    }

    pub(crate) fn metadata_ready(&self) {
        self.metadata.set(Some(self.start.elapsed()));
    }

    pub(crate) fn decide(&self, decision: Decision) {
        self.decision.set(Some((decision, self.start.elapsed())));
    }

    pub(crate) fn finish(&self, success: bool) {
        let elapsed = self.start.elapsed().as_micros();
        let (decision, duration) = self
            .decision
            .get()
            .unwrap_or((Decision::Undecided, Duration::ZERO));
        if let Some(sink) = &self.observer {
            let stats = self.stats.get();
            let record = Box::new(UnitRecord {
                unit: self.unit,
                package: format!("{}@{}", self.package.name(), self.package.version()),
                mode: self.mode,
                decision,
                publication: self.publication.get(),
                withheld: self.withheld.take(),
                entry: self.entry.get(),
                restored_bytes: self.restored_bytes.get(),
                success,
                start_us: sink.offset(self.start),
                job_us: elapsed as u64,
                metadata_us: self.metadata.get().map(micros),
                decision_us: micros(duration),
                lease_wait_us: micros(self.lease_wait),
                request_us: self.timings.request_us.get() as u64,
                restore_us: self.timings.restore_us.get() as u64,
                command_us: self.timings.command_us.get() as u64,
                record_us: self.timings.record_us.get() as u64,
                peak_rss: stats.peak_rss,
                cpu_user_us: stats.cpu.map(|cpu| micros(cpu.user)),
                cpu_system_us: stats.cpu.map(|cpu| micros(cpu.system)),
            });
            if let Some(deferred) = self.deferred.take() {
                let _ = deferred.record.set((sink.clone(), record));
            } else {
                sink.send(Event::Unit(record));
            }
        }
        let Some(report) = &self.report else { return };
        let outcome = match decision {
            Decision::Fresh => "fresh",
            Decision::Bypass(_) => "bypass",
            Decision::Miss(_) => "miss",
            Decision::Installed => "installed",
            Decision::Undecided => "undecided",
        };
        {
            let mut report = report.0.lock().unwrap();
            let totals = report.entry(outcome).or_default();
            totals.jobs += 1;
            totals.job_us += elapsed;
            totals.decision_us += duration.as_micros();
        }
        let stats = self.stats.get();
        tracing::debug!(target: "cargo::build_cache_report", "build-cache-unit-v1 {}",
        serde_json::json!({
            "identity": self.identity,
            "decision": decision,
            "timings": self.timings,
            "publication": self.publication.get(),
            "job_us": elapsed,
            "decision_us": duration.as_micros(),
            "success": success,
            "peak_rss": stats.peak_rss,
            "cpu_user_us": stats.cpu.map(|cpu|cpu.user.as_micros()),
            "cpu_system_us": stats.cpu.map(|cpu|cpu.system.as_micros()),
        }));
    }
}
