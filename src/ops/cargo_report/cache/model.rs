//! Cost history is local to the report window. Match across worktrees only
//! on the same artifact entry, machine class and configured parallelism.
//! A compile contributes its full job duration, including cache miss and
//! publication work. This models another miss with storage still enabled.

use std::collections::BTreeMap;
use std::sync::Arc;

use cargo_util::collections::HashMap;
use serde::Serialize;

use super::Run;
use super::estimates::{Dependency, History, Range, Release, Sample, Unit};
use crate::shared_storage::analysis::{self, UnitRecord};
use crate::shared_storage::build_cache::report::{Decision, PublicationStatus};
use crate::shared_storage::keys::ContentHash;

#[derive(Clone, Eq, PartialEq, Hash)]
struct Key {
    machine: Arc<str>,
    jobs: u32,
    entry: ContentHash,
}

#[derive(Default)]
pub(super) struct Model {
    history: History<Key>,
    pending: BTreeMap<i128, Vec<(Key, Sample)>>,
    pending_count: usize,
    last_cpu: HashMap<u64, u64>,
    pub summary: Summary,
}

#[derive(Default, Serialize)]
pub(super) struct Summary {
    pub restored: usize,
    pub wall_matches: usize,
    pub cpu_matches: usize,
    pub single_wall_matches: usize,
    pub single_cpu_matches: usize,
    pub cpu_us: Option<Range>,
    pub elapsed_us: Option<Range>,
    pub modeled_runs: usize,
    pub measured_graph_us: u128,
    pub baseline_us: u128,
    pub recompiled_us: u128,
    pub absolute_error_us: u128,
}

impl Model {
    /// Visit runs in ascending start time, including ties.
    pub(super) fn observe(&mut self, run: &Run) {
        self.last_cpu.clear();
        // Allow for millisecond truncation of start times. Equality might
        // indicate overlap, and sessions can finish out of start order.
        while let Some(entry) = self.pending.first_entry() {
            if *entry.key() >= i128::from(run.timestamp_ms) {
                break;
            }
            let samples = entry.remove();
            self.pending_count -= samples.len();
            for (key, sample) in samples {
                self.history.record(key, sample);
            }
        }

        // Include uncovered restores in the denominator even if the graph
        // cannot be replayed. Do not learn from failed or incomplete runs.
        self.summary.restored += run
            .units
            .iter()
            .filter(|u| matches!(u.decision, Decision::Installed))
            .count();
        let Some(graph) = Graph::from_run(run) else {
            return;
        };
        let estimate = self.history.estimate(run.jobs as usize, &graph.units);
        let summary = &mut self.summary;
        summary.wall_matches += estimate.wall_matches;
        summary.cpu_matches += estimate.cpu_matches;
        summary.single_wall_matches += estimate.single_wall_matches;
        summary.single_cpu_matches += estimate.single_cpu_matches;
        if let Some(cpu) = estimate.cpu_us {
            accumulate(&mut summary.cpu_us, cpu);
        }
        if let Some(replay) = estimate.elapsed_us {
            accumulate(&mut summary.elapsed_us, replay.saved);
            summary.modeled_runs += 1;
            summary.measured_graph_us += graph.span;
            summary.baseline_us += replay.observed;
            summary.recompiled_us += replay.recompiled;
            summary.absolute_error_us += replay.observed.abs_diff(graph.span);
        }
        let end = i128::from(run.timestamp_ms) + i128::from(run.elapsed_us.div_ceil(1000));
        for (record, unit) in graph.records.iter().zip(&graph.units) {
            if let Some(key) = &unit.restored
                && let Some(cost) = self.history.cpu(key)
            {
                self.last_cpu.insert(record.unit, cost.us.median as u64);
            }
            // Bound memory even if an entire history overlaps. Discarding
            // samples only reduces coverage.
            if self.pending_count < 65_536
                && let Some(entry) = productive_entry(record)
            {
                let key = Key {
                    machine: graph.machine.clone(),
                    jobs: run.jobs,
                    entry,
                };
                self.pending
                    .entry(end)
                    .or_default()
                    .push((key, unit.observed));
                self.pending_count += 1;
            }
        }
    }

    pub(super) fn last_cpu_us(&self, unit: u64) -> Option<u64> {
        self.last_cpu.get(&unit).copied()
    }
}

// Only learn from commands that actually produced a locally reusable entry.
// A failed upload queue still leaves the local entry intact.
fn productive_entry(unit: &UnitRecord) -> Option<ContentHash> {
    use PublicationStatus::{Local, QueueError, Submitted};
    if unit.success
        && unit.command_us > 0
        && matches!(unit.decision, Decision::Miss(_))
        && matches!(unit.publication, Some(Local | Submitted | QueueError))
    {
        unit.entry
    } else {
        None
    }
}

struct Graph<'a> {
    machine: Arc<str>,
    records: Vec<&'a UnitRecord>,
    units: Vec<Unit<Key>>,
    span: u128,
}

impl<'a> Graph<'a> {
    fn from_run(run: &'a Run) -> Option<Self> {
        if !run.success
            || run.dropped != 0
            || run.graphs != 1
            || run.jobs == 0
            || run.machine.is_empty()
            || run.edges.len() != run.units.len()
        {
            return None;
        }
        let machine: Arc<str> = Arc::from(run.machine.as_str());
        let mut records: Vec<_> = run.units.iter().collect();
        records.sort_by_key(|r| r.start_us);
        let mut end = 0;
        let mut indices = HashMap::default();
        let mut units = Vec::with_capacity(records.len());
        for record in &records {
            let finish = record.start_us.checked_add(record.job_us)?;
            if !record.success
                || finish > run.elapsed_us
                || record.command_us > record.job_us
                || record.metadata_us.is_some_and(|t| t > record.job_us)
            {
                return None;
            }
            end = end.max(finish);
            let mut dependencies = Vec::new();
            // Resolve only already-started producers. This also rejects
            // cycles, missing units and ambiguous zero-duration ties.
            for dep in run.edges.get(&record.unit)? {
                let unit: usize = *indices.get(&dep.unit)?;
                let producer = records[unit];
                let (release, delay) = match dep.release {
                    analysis::Release::Metadata => (
                        Release::Metadata,
                        producer.metadata_us.unwrap_or(producer.job_us),
                    ),
                    analysis::Release::Finish => (Release::Finish, producer.job_us),
                };
                if producer.start_us + delay > record.start_us {
                    return None;
                }
                dependencies.push(Dependency { unit, release });
            }
            if indices.insert(record.unit, units.len()).is_some() {
                return None;
            }
            let observed = Sample {
                wall_us: record.job_us,
                metadata_us: record.metadata_us,
                cpu_us: record
                    .cpu_user_us
                    .zip(record.cpu_system_us)
                    .and_then(|(u, s)| u.checked_add(s)),
            };
            let restored = match record.decision {
                Decision::Installed => record.entry.map(|entry| Key {
                    machine: machine.clone(),
                    jobs: run.jobs,
                    entry,
                }),
                _ => None,
            };
            units.push(Unit {
                observed,
                restored,
                dependencies,
            });
        }
        let span = u128::from(end - records.first()?.start_us);
        Some(Self {
            machine,
            records,
            units,
            span,
        })
    }
}

fn accumulate(total: &mut Option<Range>, range: Range) {
    let total = total.get_or_insert_default();
    total.low += range.low;
    total.median += range.median;
    total.high += range.high;
}

impl Summary {
    pub(super) fn text(&self) -> String {
        fn seconds(us: i128) -> String {
            format!("{:.3}s", us as f64 / 1e6)
        }
        fn describe(range: Option<Range>) -> String {
            match range {
                Some(r) => format!(
                    "{} ({} to {})",
                    seconds(r.median),
                    seconds(r.low),
                    seconds(r.high)
                ),
                None => "unknown".to_owned(),
            }
        }
        format!(
            "Estimated gross CPU avoided {} ({}/{} restores matched, {} with one sample)\n\
             Estimated elapsed savings {} ({}/{} restores matched, {} with one sample)\n\
             Graph replay over {} runs, measured {}, modeled {}, sum of absolute errors {}\n\
             Ranges show sensitivity to historical quartiles. Unmatched jobs retain observed times.",
            describe(self.cpu_us),
            self.cpu_matches,
            self.restored,
            self.single_cpu_matches,
            describe(self.elapsed_us),
            self.wall_matches,
            self.restored,
            self.single_wall_matches,
            self.modeled_runs,
            seconds(self.measured_graph_us as i128),
            seconds(self.baseline_us as i128),
            seconds(self.absolute_error_us as i128)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::CompileMode;
    use crate::shared_storage::build_cache::report::Miss;

    fn compile() -> Run {
        let unit = UnitRecord {
            unit: 42,
            package: "example@1.0.0".to_owned(),
            mode: CompileMode::Build,
            decision: Decision::Miss(Miss::NoMatch),
            publication: Some(PublicationStatus::Local),
            withheld: None,
            entry: Some(ContentHash::of_bytes(b"entry")),
            restored_bytes: 0,
            success: true,
            start_us: 0,
            job_us: 8000,
            metadata_us: Some(2000),
            decision_us: 10,
            lease_wait_us: 0,
            request_us: 1,
            restore_us: 0,
            command_us: 7000,
            record_us: 10,
            peak_rss: None,
            cpu_user_us: Some(5000),
            cpu_system_us: Some(1000),
        };
        Run {
            timestamp_ms: 0,
            elapsed_us: 10000,
            machine: "desktop".to_owned(),
            worktree: Some("producer".to_owned()),
            jobs: 2,
            graphs: 1,
            success: true,
            units: vec![unit],
            edges: BTreeMap::from([(42, Vec::new())]),
            ..Run::default()
        }
    }

    fn restore(timestamp_ms: i64) -> Run {
        let mut run = compile();
        run.timestamp_ms = timestamp_ms;
        run.worktree = Some("consumer".to_owned());
        let unit = &mut run.units[0];
        unit.decision = Decision::Installed;
        unit.publication = None;
        unit.job_us = 1000;
        unit.metadata_us = None;
        unit.command_us = 0;
        unit.cpu_user_us = None;
        unit.cpu_system_us = None;
        run
    }

    #[test]
    fn wait_for_completion_even_across_worktrees() {
        let mut model = Model::default();
        model.observe(&compile());
        for start in [0, 9, 10] {
            model.observe(&restore(start));
            assert_eq!(model.last_cpu_us(42), None);
        }
        model.observe(&restore(11));
        assert_eq!(model.last_cpu_us(42), Some(6000));
        assert_eq!(model.summary.restored, 4);
        assert_eq!(model.summary.cpu_matches, 1);
        assert_eq!(model.summary.elapsed_us.unwrap().median, 7000);
        let mut other = restore(12);
        other.jobs = 1;
        model.observe(&other);
        assert_eq!(model.last_cpu_us(42), None);
        other.jobs = 2;
        other.machine = "server".to_owned();
        model.observe(&other);
        assert_eq!(model.summary.wall_matches, 1);
    }

    #[test]
    fn discard_invalid_or_unproductive_samples() {
        let mut model = Model::default();
        let mut run = compile();
        run.dropped = 1;
        model.observe(&run);
        run.dropped = 0;
        run.success = false;
        model.observe(&run);
        run.success = true;
        run.units[0].command_us = 0;
        model.observe(&run);
        run.units[0].command_us = 1;
        run.edges.clear();
        model.observe(&run);
        model.observe(&restore(20));
        assert_eq!(model.summary.restored, 1);
        assert!(model.summary.cpu_us.is_none());
        assert!(model.summary.elapsed_us.is_none());
    }

    #[test]
    fn replay_in_dispatch_order_and_report_baseline_error() {
        let mut model = Model::default();
        let mut producer = compile();
        producer.units[0].cpu_system_us = None;
        model.observe(&producer);
        let mut run = restore(20);
        let mut consumer = compile().units.pop().unwrap();
        consumer.unit = 7;
        consumer.start_us = 1500;
        run.units.insert(0, consumer);
        run.edges.insert(
            7,
            vec![analysis::Dependency {
                unit: 42,
                release: analysis::Release::Metadata,
            }],
        );
        model.observe(&run);
        assert_eq!(model.summary.measured_graph_us, 9500);
        assert_eq!(model.summary.baseline_us, 9000);
        assert_eq!(model.summary.absolute_error_us, 500);
        assert_eq!(model.summary.recompiled_us, 10000);
        assert_eq!(model.summary.elapsed_us.unwrap().median, 1000);
        assert!(model.summary.cpu_us.is_none());
    }
}
