//! One decision per dispatched job. Speculative reads and lease probes are
//! deliberately outside this measurement.
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::{BuildRunner, Bypass, Unit};

#[derive(Clone, Copy, Serialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "kebab-case")]
pub(crate) enum Decision {
    Fresh,
    Bypass(Bypass),
    Miss(Miss),
    Installed,
    Undecided,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Miss {
    Pipelined,
    NoMatch,
    EmptyIndex,
    RequestMismatch,
    EnvironmentMismatch,
    ManifestUnavailable,
    ChangedInputs,
    StageError,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PublicationStatus {
    Diagnostics,
    ChangedInputs,
    UnverifiedInput,
    MissingInputs,
    EnvironmentMismatch,
    OutputLayout,
    EmbeddedPath,
    UnsupportedScript,
    PipelineInputs,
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

pub(crate) struct Measurement {
    report: Arc<Report>,
    identity: serde_json::Value,
    start: Instant,
    decision: Cell<Option<(Decision, Duration)>>,
    pub(crate) timings: Timings,
    pub(crate) publication: Cell<Option<PublicationStatus>>,
}

impl Measurement {
    pub(crate) fn start(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Box<Self>> {
        Some(Box::new(Self {
            report: runner.unit_cache.as_ref()?.report.clone()?,
            identity: serde_json::json!({
                "unit": runner.bcx.unit_to_index[unit].0,
                "package": unit.pkg.name().as_str(),
                "version": unit.pkg.version(),
                "target": unit.target.name(),
                "kind": unit.target.kind(),
                "mode": unit.mode,
                "test": unit.mode.is_rustc_test(),
            }),
            start: Instant::now(),
            decision: Cell::new(None),
            timings: Timings::default(),
            publication: Cell::new(None),
        }))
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
        let outcome = match decision {
            Decision::Fresh => "fresh",
            Decision::Bypass(_) => "bypass",
            Decision::Miss(_) => "miss",
            Decision::Installed => "installed",
            Decision::Undecided => "undecided",
        };
        {
            let mut report = self.report.0.lock().unwrap();
            let totals = report.entry(outcome).or_default();
            totals.jobs += 1;
            totals.job_us += elapsed;
            totals.decision_us += duration.as_micros();
        }
        tracing::debug!(target: "cargo::build_cache_report", "build-cache-unit-v1 {}",
        serde_json::json!({
            "identity": self.identity,
            "decision": decision,
            "timings": self.timings,
            "publication": self.publication.get(),
            "job_us": elapsed,
            "decision_us": duration.as_micros(),
            "success": success,
        }));
    }
}
