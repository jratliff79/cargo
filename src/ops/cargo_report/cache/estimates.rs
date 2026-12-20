//! Estimate the effect of replacing observed restores with local compilation.
//!
//! Record successful compilations in chronological order, after estimating
//! their session. The caller defines comparability through the key. Do not
//! fall back to a package name when an exact match is unavailable.
//!
//! CPU is gross compile work. Elapsed savings compare two schedules of the
//! same graph, retaining the observed duration of *every* unmatched unit.
//! This includes the cost of a matched restore in the baseline. Neither
//! schedule models jobserver contention, cache-induced changes to downstream
//! decisions, or time outside the graph. Compare the baseline to measured
//! elapsed time before interpreting the difference.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::VecDeque;
use std::hash::Hash;

use cargo_util::collections::HashMap;
use serde::Serialize;

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub wall_us: u64,
    /// Offset from start. Absent metadata becomes available at completion.
    pub metadata_us: Option<u64>,
    pub cpu_us: Option<u64>,
}

pub struct Unit<K> {
    pub observed: Sample,
    /// Only actual restores are candidates for substitution.
    pub restored: Option<K>,
    pub dependencies: Vec<Dependency>,
}

pub struct Dependency {
    /// Index into the supplied unit slice.
    pub unit: usize,
    pub release: Release,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Release {
    Metadata,
    Finish,
}

/// Sensitivity to the input quartiles, not a statistical confidence interval.
/// One observation gives no information about variation, even if low == high.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Range {
    pub low: i128,
    pub median: i128,
    pub high: i128,
}

#[derive(Debug, Serialize)]
pub struct Cost {
    pub samples: usize,
    pub us: Range,
}

#[derive(Debug, Default, Serialize)]
pub struct Estimate {
    pub restored: usize,
    pub wall_matches: usize,
    pub cpu_matches: usize,
    pub single_wall_matches: usize,
    pub single_cpu_matches: usize,
    /// Sum of matched compilation costs, before charging for restore CPU.
    pub cpu_us: Option<Range>,
    /// Absent on malformed graphs, zero job slots or no wall matches.
    pub elapsed_us: Option<Replay>,
}

#[derive(Debug, Serialize)]
pub struct Replay {
    /// Modeled baseline with restores.
    pub observed: u128,
    /// Modeled makespan using median compilation durations.
    pub recompiled: u128,
    /// Signed to preserve slowdowns. Extremes span all three schedules.
    pub saved: Range,
}

// Keep a bounded window even when processing long histories. Evict keys in
// insertion order. An eviction reduces coverage rather than inventing a cost.
const MAX_KEYS: usize = 65_536;
const MAX_SAMPLES: usize = 32;

pub struct History<K> {
    samples: HashMap<K, VecDeque<Sample>>,
    keys: VecDeque<K>,
}

impl<K> Default for History<K> {
    fn default() -> Self {
        Self {
            samples: HashMap::default(),
            keys: VecDeque::new(),
        }
    }
}

impl<K: Clone + Eq + Hash> History<K> {
    pub fn record(&mut self, key: K, sample: Sample) {
        if sample
            .metadata_us
            .is_some_and(|offset| offset > sample.wall_us)
        {
            return;
        }
        if !self.samples.contains_key(&key) {
            if self.keys.len() == MAX_KEYS {
                self.samples.remove(&self.keys.pop_front().unwrap());
            }
            self.keys.push_back(key.clone());
        }
        let samples = self.samples.entry(key).or_default();
        if samples.len() == MAX_SAMPLES {
            samples.pop_front();
        }
        samples.push_back(sample);
    }

    pub fn cpu(&self, key: &K) -> Option<Cost> {
        let mut cpu: Vec<_> = self
            .samples
            .get(key)?
            .iter()
            .filter_map(|s| s.cpu_us)
            .collect();
        if cpu.is_empty() {
            return None;
        }
        cpu.sort_unstable();
        let [low, median, high] = quartiles(&cpu);
        Some(Cost {
            samples: cpu.len(),
            us: Range {
                low: low.into(),
                median: median.into(),
                high: high.into(),
            },
        })
    }

    /// Supply units in dispatch order for deterministic ready-queue priority.
    pub fn estimate(&self, jobs: usize, units: &[Unit<K>]) -> Estimate {
        let mut result = Estimate::default();
        let mut scenarios = Vec::with_capacity(units.len());
        for unit in units {
            let mut durations = [unit.observed; 3];
            if let Some(key) = &unit.restored {
                result.restored += 1;
                if let Some(samples) = self.samples.get(key) {
                    result.wall_matches += 1;
                    result.single_wall_matches += usize::from(samples.len() == 1);
                    // Retain the metadata offset paired with each wall duration.
                    let mut wall: Vec<_> = samples.iter().copied().collect();
                    wall.sort_unstable_by_key(|s| (s.wall_us, s.metadata_us.unwrap_or(s.wall_us)));
                    durations = quartiles(&wall);
                }
                if let Some(cpu) = self.cpu(key) {
                    result.cpu_matches += 1;
                    result.single_cpu_matches += usize::from(cpu.samples == 1);
                    let total = result.cpu_us.get_or_insert_default();
                    total.low += cpu.us.low;
                    total.median += cpu.us.median;
                    total.high += cpu.us.high;
                }
            }
            scenarios.push(durations);
        }
        if jobs > 0 && result.wall_matches > 0 {
            result.elapsed_us = replay(jobs, units, &scenarios);
        }
        result
    }
}

// Nearest-rank quartiles preserve actual wall/metadata pairs. For even
// sample counts the central estimate uses the lower median.
fn quartiles<T: Copy>(sorted: &[T]) -> [T; 3] {
    [1, 2, 3].map(|q| sorted[(q * sorted.len()).div_ceil(4) - 1])
}

#[derive(Default)]
struct Consumers {
    metadata: Vec<usize>,
    finish: Vec<usize>,
}

impl Consumers {
    fn at(&mut self, release: Release) -> &mut Vec<usize> {
        match release {
            Release::Metadata => &mut self.metadata,
            Release::Finish => &mut self.finish,
        }
    }
}

fn replay<K>(jobs: usize, units: &[Unit<K>], scenarios: &[[Sample; 3]]) -> Option<Replay> {
    let mut consumers: Vec<_> = units.iter().map(|_| Consumers::default()).collect();
    for (index, unit) in units.iter().enumerate() {
        if unit
            .observed
            .metadata_us
            .is_some_and(|offset| offset > unit.observed.wall_us)
        {
            return None;
        }
        for dep in &unit.dependencies {
            consumers.get_mut(dep.unit)?.at(dep.release).push(index);
        }
    }
    let observed = schedule(jobs, units, &consumers, |i| units[i].observed)?;
    let alternative = |q: usize| schedule(jobs, units, &consumers, |i| scenarios[i][q]);
    let recompiled = alternative(1)?;
    // A different release order can change slot allocation, so larger
    // durations do not necessarily produce a longer schedule.
    let delta = |time: u128| time as i128 - observed as i128;
    let median = delta(recompiled);
    let first = delta(alternative(0)?);
    let third = delta(alternative(2)?);
    Some(Replay {
        observed,
        recompiled,
        saved: Range {
            low: median.min(first).min(third),
            median,
            high: median.max(first).max(third),
        },
    })
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct Event {
    time: u128,
    unit: usize,
    release: Release,
}

/// Each edge is visited once and each unit queues at most two events.
/// Only completion returns a slot, even when consumers start on metadata.
fn schedule<K>(
    jobs: usize,
    units: &[Unit<K>],
    consumers: &[Consumers],
    duration: impl Fn(usize) -> Sample,
) -> Option<u128> {
    let mut waiting: Vec<_> = units.iter().map(|u| u.dependencies.len()).collect();
    let mut ready = BinaryHeap::new();
    for (index, &count) in waiting.iter().enumerate() {
        if count == 0 {
            ready.push(Reverse(index));
        }
    }
    let mut events = BinaryHeap::new();
    let mut slots = jobs;
    let mut time = 0;
    let mut finished = 0;
    while finished < units.len() {
        while slots > 0
            && let Some(Reverse(unit)) = ready.pop()
        {
            slots -= 1;
            let sample = duration(unit);
            let mut enqueue = |offset: u64, release| {
                events.push(Reverse(Event {
                    time: time + u128::from(offset),
                    unit,
                    release,
                }));
            };
            if !consumers[unit].metadata.is_empty() {
                enqueue(
                    sample.metadata_us.unwrap_or(sample.wall_us),
                    Release::Metadata,
                );
            }
            enqueue(sample.wall_us, Release::Finish);
            if events.peek().is_some_and(|e| e.0.time == time) {
                break;
            }
        }
        // No events before all units finish means a cycle.
        time = events.peek()?.0.time;
        while events.peek().is_some_and(|e| e.0.time == time) {
            let Reverse(event) = events.pop().unwrap();
            let consumers = &consumers[event.unit];
            let released = match event.release {
                Release::Metadata => &consumers.metadata,
                Release::Finish => {
                    slots += 1;
                    finished += 1;
                    &consumers.finish
                }
            };
            for &index in released {
                waiting[index] -= 1;
                if waiting[index] == 0 {
                    ready.push(Reverse(index));
                }
            }
        }
    }
    Some(time)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(wall_us: u64) -> Sample {
        Sample {
            wall_us,
            metadata_us: None,
            cpu_us: None,
        }
    }

    fn job(wall_us: u64, restored: Option<char>) -> Unit<char> {
        Unit {
            observed: sample(wall_us),
            restored,
            dependencies: vec![],
        }
    }

    #[test]
    fn partial_coverage_and_variation() {
        let mut history = History::default();
        for t in [12, 8, 10, 14, 6] {
            history.record(
                'a',
                Sample {
                    cpu_us: Some(t * 2),
                    ..sample(t)
                },
            );
        }
        history.record('b', sample(20));
        let units = [
            job(1, Some('a')),
            job(2, Some('b')),
            job(3, Some('c')),
            job(4, None),
        ];
        let estimate = history.estimate(1, &units);
        assert_eq!(estimate.restored, 3);
        assert_eq!(estimate.wall_matches, 2);
        assert_eq!(estimate.single_wall_matches, 1);
        assert_eq!(estimate.cpu_matches, 1);
        assert_eq!(estimate.single_cpu_matches, 0);
        let cpu = estimate.cpu_us.unwrap();
        assert_eq!([cpu.low, cpu.median, cpu.high], [16, 20, 24]);
        let replay = estimate.elapsed_us.unwrap();
        assert_eq!(replay.observed, 10);
        assert_eq!(replay.recompiled, 37);
        let saved = replay.saved;
        assert_eq!([saved.low, saved.median, saved.high], [25, 27, 29]);
    }

    #[test]
    fn parallel_work_can_hide_a_slow_restore() {
        let mut history = History::default();
        history.record('a', sample(3));
        let units = [job(8, Some('a')), job(20, None)];
        let serial = history.estimate(1, &units);
        assert_eq!(serial.elapsed_us.unwrap().saved.median, -5);
        assert!(serial.cpu_us.is_none());
        let parallel = history.estimate(2, &units);
        assert_eq!(parallel.elapsed_us.unwrap().saved.median, 0);
    }

    #[test]
    fn metadata_releases_consumers_but_keeps_slot() {
        let mut history = History::default();
        history.record(
            'a',
            Sample {
                metadata_us: Some(2),
                ..sample(10)
            },
        );
        let mut units = [job(1, Some('a')), job(12, None), job(6, None), job(1, None)];
        for consumer in &mut units[1..3] {
            consumer.dependencies.push(Dependency {
                unit: 0,
                release: Release::Metadata,
            });
        }
        units[3].dependencies.push(Dependency {
            unit: 0,
            release: Release::Finish,
        });
        let run = |jobs| history.estimate(jobs, &units).elapsed_us.unwrap();
        assert_eq!(run(1).recompiled, 29);
        // Slots run a (0..10) then c (10..16), and b (2..14) then d (14..15).
        assert_eq!(run(2).recompiled, 16);
        assert_eq!(run(2).observed, 13);
        assert_eq!(run(4).recompiled, 14);
        units[3].observed = sample(12);
        let full = history.estimate(4, &units).elapsed_us.unwrap();
        assert_eq!(full.recompiled, 22);
    }

    #[test]
    fn distinguish_zero_from_unknown_and_reject_malformed_graphs() {
        let mut history = History::default();
        let mut units = [job(0, Some('a'))];
        let unknown = history.estimate(1, &units);
        assert!(unknown.cpu_us.is_none());
        assert!(unknown.elapsed_us.is_none());
        history.record(
            'a',
            Sample {
                cpu_us: Some(0),
                ..sample(0)
            },
        );
        let zero = history.estimate(1, &units);
        assert_eq!(zero.cpu_us.unwrap().median, 0);
        assert_eq!(zero.single_cpu_matches, 1);
        assert_eq!(zero.elapsed_us.unwrap().saved.median, 0);
        assert!(history.estimate(0, &units).elapsed_us.is_none());
        units[0].observed.metadata_us = Some(1);
        assert!(history.estimate(1, &units).elapsed_us.is_none());
        units[0].observed.metadata_us = None;
        for index in [0, 1] {
            units[0].dependencies = vec![Dependency {
                unit: index,
                release: Release::Finish,
            }];
            let estimate = history.estimate(1, &units);
            assert!(estimate.elapsed_us.is_none());
            assert!(estimate.cpu_us.is_some());
        }
    }

    #[test]
    fn longer_compile_can_release_metadata_earlier() {
        let mut history = History::default();
        for wall_us in [10, 11, 12] {
            history.record(
                'a',
                Sample {
                    metadata_us: Some(12 - wall_us),
                    ..sample(wall_us)
                },
            );
        }
        let mut units = [job(1, Some('a')), job(20, None)];
        units[1].dependencies.push(Dependency {
            unit: 0,
            release: Release::Metadata,
        });
        let saved = history.estimate(2, &units).elapsed_us.unwrap().saved;
        assert_eq!([saved.low, saved.median, saved.high], [-1, 0, 1]);
    }

    #[test]
    fn recent_observations_replace_old_costs() {
        let mut history = History::default();
        history.record(
            'a',
            Sample {
                cpu_us: Some(100),
                ..sample(1)
            },
        );
        for _ in 0..MAX_SAMPLES {
            history.record('a', sample(0));
        }
        assert!(history.cpu(&'a').is_none());
        let units = [job(1, Some('a'))];
        assert_eq!(
            history.estimate(1, &units).elapsed_us.unwrap().recompiled,
            0
        );
    }
}
