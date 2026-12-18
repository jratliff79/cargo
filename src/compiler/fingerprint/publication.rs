//! Evidence that a consumer was published after its changed inputs.
//!
//! An invocation timestamp can repeat and a short hash can survive a source
//! edit. Neither by itself identifies a generation. In particular, never use
//! the short file's mtime, which another Cargo may touch on a fresh build.

use std::io;

use cargo_util::paths;
use filetime::FileTime;

use crate::CargoResult;
use crate::compiler::inspection::UnitRead;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Observation {
    Unavailable,
    Invalid,
    Present(Marker),
}

impl Observation {
    pub(super) fn from_publication(
        publication: &CargoResult<String>,
        start: impl FnOnce() -> Option<FileTime>,
    ) -> Self {
        match publication {
            Ok(contents) => {
                // Compare the same lowercase hexadecimal representation as the freshness check.
                let mut bytes = [0; size_of::<u64>()];
                if contents.len() != 2 * bytes.len()
                    || contents.as_bytes().iter().any(u8::is_ascii_uppercase)
                    || hex::decode_to_slice(contents, &mut bytes).is_err()
                {
                    return Self::Invalid;
                }
                Self::Present(Marker {
                    hash: u64::from_le_bytes(bytes),
                    start: start(),
                })
            }
            Err(error) => match error.downcast_ref::<io::Error>() {
                Some(e) if e.kind() != io::ErrorKind::NotFound => Self::Unavailable,
                _ => Self::Invalid,
            },
        }
    }

    pub(super) fn read(read: &UnitRead<'_, '_, '_>) -> Self {
        let publication = paths::read(&read.marker());
        Self::from_publication(&publication, || {
            paths::mtime(&read.runner().files().timestamp_file(read.unit())).ok()
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Marker {
    pub(super) hash: u64,
    pub(super) start: Option<FileTime>,
}

impl Marker {
    pub(super) fn changed_since(self, observation: Observation) -> bool {
        match observation {
            Observation::Unavailable => false,
            Observation::Invalid => true,
            Observation::Present(previous) => {
                self.hash != previous.hash
                    || matches!((self.start, previous.start), (Some(a), Some(b)) if a != b)
            }
        }
    }
}

/// One protected observation can cover several completed dependencies.
/// Later replacements still need ordering evidence, even when a previous
/// observation proves ordering for other inputs.
#[derive(Debug)]
pub(super) struct Evidence {
    planned: Observation,
    baseline: Option<Observation>,
    uncovered: Uncovered,
}

/// The maximum invocation time suffices to check strict ordering against
/// every uncovered input. One missing invocation defeats that inference.
#[derive(Debug)]
enum Uncovered {
    None,
    Latest(FileTime),
    Unknown,
}

impl Evidence {
    pub(super) fn covers(&self, candidate: Marker) -> bool {
        if let Some(baseline) = self.baseline
            && !candidate.changed_since(baseline)
        {
            return false;
        }
        match self.uncovered {
            Uncovered::None => true,
            Uncovered::Unknown => false,
            Uncovered::Latest(input) => {
                candidate.changed_since(self.planned)
                    && candidate.start.is_some_and(|start| start > input)
            }
        }
    }

    pub(super) fn has_baseline(&self) -> bool {
        self.baseline.is_some()
    }

    /// A busy producer can pass its own validation, but its consumers
    /// could still have been built against a previous publication.
    pub(super) fn may_have_changed(&self, candidate: Marker) -> bool {
        // Missing times can prove neither ordering nor identity.
        candidate.start.is_none()
            || self.planned != Observation::Present(candidate)
            || self
                .baseline
                .is_some_and(|baseline| baseline != Observation::Present(candidate))
    }

    pub(super) fn new(planned: Observation) -> Self {
        Self {
            planned,
            baseline: None,
            uncovered: Uncovered::None,
        }
    }

    /// Sampled with the affected inputs protected. This rules out the
    /// observed publication even if its timestamp is far in the future.
    pub(super) fn observed(&mut self, observation: Observation) {
        if observation != Observation::Unavailable {
            self.baseline = Some(observation);
            self.uncovered = Uncovered::None;
        }
    }

    /// A newly completed input is not covered by an earlier sample.
    pub(super) fn replaced(&mut self, start: Option<FileTime>) {
        self.uncovered = match (&self.uncovered, start) {
            (Uncovered::Unknown, _) | (_, None) => Uncovered::Unknown,
            (Uncovered::None, Some(time)) => Uncovered::Latest(time),
            (Uncovered::Latest(previous), Some(time)) => Uncovered::Latest(time.max(*previous)),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(hash: u64, start: i64) -> Marker {
        Marker {
            hash,
            start: Some(FileTime::from_unix_time(start, 0)),
        }
    }

    #[test]
    fn busy_absent_and_missing_timestamps_are_distinct() {
        let candidate = marker(1, 30);
        let mut evidence = Evidence::new(Observation::Unavailable);
        assert!(evidence.may_have_changed(candidate));
        evidence.replaced(marker(2, 20).start);
        assert!(!evidence.covers(candidate));
        evidence.observed(Observation::Invalid);
        assert!(evidence.covers(candidate));
        evidence.replaced(None);
        assert!(!evidence.covers(candidate));
        let no_stamp = Marker {
            start: None,
            ..candidate
        };
        assert!(!candidate.changed_since(Observation::Present(no_stamp)));
        assert!(!no_stamp.changed_since(Observation::Present(candidate)));

        let missing = Evidence::new(Observation::Present(no_stamp));
        let known = Evidence::new(Observation::Present(candidate));
        assert!(missing.may_have_changed(candidate));
        assert!(missing.may_have_changed(no_stamp));
        assert!(known.may_have_changed(no_stamp));
        assert!(!known.may_have_changed(candidate));
    }

    #[test]
    fn each_replacement_needs_coverage() {
        let mut evidence = Evidence::new(Observation::Invalid);
        evidence.replaced(marker(1, 1).start);
        evidence.observed(Observation::Present(marker(2, 90)));
        evidence.replaced(marker(3, 50).start);
        evidence.replaced(marker(4, 30).start);
        assert!(!evidence.covers(marker(2, 90)));
        assert!(!evidence.covers(marker(2, 45)));
        assert!(evidence.covers(marker(2, 51)));
        evidence.observed(Observation::Present(marker(2, 51)));
        assert!(!evidence.covers(marker(2, 51)));
        assert!(evidence.covers(marker(5, 51)));
    }

    #[test]
    fn first_follower_can_use_same_hash_publication() {
        let old = marker(1, 10);
        let mut evidence = Evidence::new(Observation::Present(old));
        evidence.replaced(marker(2, 20).start);
        evidence.observed(Observation::Unavailable);
        assert!(evidence.covers(marker(1, 21)));
        assert!(!evidence.covers(marker(1, 20)));
        assert!(!evidence.covers(marker(1, 19)));
    }

    #[test]
    fn unchanged_and_preexisting_parent_stay_dirty() {
        let future = marker(1, 120);
        let mut evidence = Evidence::new(Observation::Present(future));
        evidence.replaced(marker(2, 20).start);
        assert!(!evidence.covers(future));
        let earlier_publication = marker(3, 130);
        evidence.observed(Observation::Present(earlier_publication));
        evidence.observed(Observation::Unavailable);
        assert!(!evidence.covers(earlier_publication));
        // Ordinary validation still checks for a non-reversed timestamp.
        assert!(evidence.covers(marker(4, 20)));
    }
}
