//! Optional, private cache observations. The build log can include complete
//! command lines. Keep this stream separate, including for source-only runs.
//! Never block compiler workers on disk or let recording change a build result.

use portable_atomic::AtomicU64;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::build_cache::macros::Withheld;
use super::build_cache::report::{Decision, PublicationStatus};
use super::keys::ContentHash;
use crate::{CargoResult, GlobalContext};

pub(crate) const SCHEMA: u32 = 1;

#[derive(Serialize, Deserialize)]
pub(crate) struct Dependency {
    pub unit: u64,
    pub release: Release,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Release {
    Metadata,
    Finish,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct UnitRecord {
    pub unit: u64,
    pub package: String,
    pub mode: crate::compiler::CompileMode,
    pub decision: Decision,
    pub publication: Option<PublicationStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld: Option<Withheld>,
    pub entry: Option<ContentHash>,
    pub restored_bytes: u64,
    pub success: bool,
    pub start_us: u64,
    pub job_us: u64,
    pub metadata_us: Option<u64>,
    pub decision_us: u64,
    pub lease_wait_us: u64,
    pub request_us: u64,
    pub restore_us: u64,
    pub command_us: u64,
    pub record_us: u64,
    pub peak_rss: Option<u64>,
    pub cpu_user_us: Option<u64>,
    pub cpu_system_us: Option<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub(crate) enum Event {
    Start {
        schema: u32,
        timestamp_ms: i64,
        project: Option<String>,
        command: String,
        machine: String,
    },
    Graph {
        worktree: String,
        jobs: u32,
        #[serde(default)]
        skipped: usize,
    },
    Edges {
        unit: u64,
        dependencies: Vec<Dependency>,
    },
    Unit(Box<UnitRecord>),
    Imported {
        entry: ContentHash,
    },
    Source {
        bytes: Option<u64>,
    },
    Capture {
        bytes: Option<u64>,
    },
    Transfer {
        totals: Option<serde_json::Value>,
        pending: usize,
        unqueued: usize,
        flush_us: u64,
    },
    End {
        health: Option<Box<super::health::Health>>,
        success: bool,
        elapsed_us: u64,
        dropped: u64,
    },
}

pub(crate) struct Settings {
    pub project: Option<String>,
    pub days: u32,
    pub mib: u32,
}

pub(crate) fn directory(gctx: &GlobalContext) -> PathBuf {
    gctx.cargo_home().as_path_unlocked().join("log/cache")
}

#[derive(Clone, Debug)]
pub(crate) struct Sink {
    start: Instant,
    sender: SyncSender<Event>,
    dropped: Arc<AtomicU64>,
}

impl Sink {
    pub(crate) fn send(&self, event: Event) {
        if self.sender.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn offset(&self, instant: Instant) -> u64 {
        micros(instant.duration_since(self.start))
    }
}

pub(crate) fn micros(duration: Duration) -> u64 {
    duration.as_micros() as u64
}

#[derive(Debug)]
pub(crate) struct Session {
    pub sink: Sink,
    writer: Mutex<Option<JoinHandle<CargoResult<()>>>>,
}

pub(crate) fn supported(command: &str) -> bool {
    matches!(
        command,
        "build"
            | "check"
            | "test"
            | "bench"
            | "doc"
            | "run"
            | "rustc"
            | "rustdoc"
            | "fetch"
            | "clean"
            | "install"
            | "fix"
    )
}

impl GlobalContext {
    /// Begin a cache history record for a supported built-in command.
    pub fn start_cache_analysis(&mut self, command: &str) -> CargoResult<()> {
        if !self.cli_unstable().build_analysis || !supported(command) {
            return Ok(());
        }
        let Some(settings) = super::tier::history_settings(self)? else {
            return Ok(());
        };
        let start = Instant::now();
        let timestamp_ms = jiff::Timestamp::now().as_millisecond();
        let header = Event::Start {
            schema: SCHEMA,
            timestamp_ms,
            command: command.to_owned(),
            project: settings.project.clone(),
            machine: crate::util::short_hash(&(
                std::env::consts::OS,
                std::env::consts::ARCH,
                thread::available_parallelism().ok(),
            )),
        };
        let dir = directory(self);
        let (sender, events) = mpsc::sync_channel(4096);
        match thread::Builder::new()
            .name("cargo-cache-log".into())
            .spawn(move || record(&dir, timestamp_ms, settings, header, events))
        {
            Ok(handle) => {
                self.storage_health.enable();
                self.cache_analysis = Some(Session {
                    sink: Sink {
                        sender,
                        start,
                        dropped: Arc::default(),
                    },
                    writer: Mutex::new(Some(handle)),
                })
            }
            Err(err) => tracing::debug!(%err,"cache history unavailable"),
        }
        Ok(())
    }

    /// Flush before process replacement or exit, including failed builds.
    pub fn finish_cache_analysis(&self, success: bool) {
        let Some(session) = &self.cache_analysis else {
            return;
        };
        let Some(writer) = session.writer.lock().unwrap().take() else {
            return;
        };
        let sink = &session.sink;
        let _ = sink.sender.send(Event::End {
            health: Some(Box::new(self.storage_health.take())),
            success,
            elapsed_us: micros(sink.start.elapsed()),
            dropped: sink.dropped.load(Ordering::Relaxed),
        });
        if !matches!(writer.join(), Ok(Ok(()))) {
            tracing::debug!("could not save cache history");
        }
    }

    pub(crate) fn cache_observer(&self) -> Option<&Sink> {
        self.cache_analysis.as_ref().map(|session| &session.sink)
    }
}

fn record(
    dir: &Path,
    timestamp_ms: i64,
    settings: Settings,
    header: Event,
    events: Receiver<Event>,
) -> CargoResult<()> {
    fs::create_dir_all(dir)?;
    let mut file = tempfile::Builder::new()
        .rand_bytes(6)
        .prefix(".record-")
        .tempfile_in(dir)?;
    let max_bytes = u64::from(settings.mib) * 1024 * 1024;
    let mut writer = BufWriter::with_capacity(
        64 * 1024,
        Limited {
            inner: file.as_file_mut(),
            remaining: max_bytes,
        },
    );
    for event in std::iter::once(header).chain(events) {
        serde_json::to_writer(&mut writer, &event)?;
        writer.write_all(b"\n")?;
        if matches!(event, Event::End { .. }) {
            writer.flush()?;
            drop(writer);
            let suffix = file.path().file_name().unwrap().to_string_lossy();
            let name = format!("{timestamp_ms}-{}.jsonl", &suffix[".record-".len()..]);
            file.persist_noclobber(dir.join(name))?;
            prune(dir, timestamp_ms, &settings)?;
            break;
        }
    }
    Ok(())
}

// Limit a single invocation too, even if its producer never finishes.
struct Limited<W> {
    inner: W,
    remaining: u64,
}
impl<W: Write> Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let len = self.remaining.min(bytes.len() as u64) as usize;
        let count = self.inner.write(&bytes[..len])?;
        self.remaining -= count as u64;
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) fn timestamp(name: &str) -> Option<i64> {
    let (ms, random) = name.strip_suffix(".jsonl")?.split_once('-')?;
    (random.len() == 6 && random.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(())?;
    ms.parse().ok()
}

fn prune(dir: &Path, now: i64, settings: &Settings) -> CargoResult<()> {
    let cutoff = now - i64::from(settings.days) * 86_400_000;
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        if let Some(time) = timestamp(&entry.file_name().to_string_lossy())
            && entry.file_type().is_ok_and(|ty| ty.is_file())
        {
            files.push((time, entry.path()));
        }
    }
    files.sort_unstable();
    let mut bytes = 0_u64;
    for (time, path) in files.into_iter().rev() {
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        bytes = bytes.saturating_add(meta.len());
        if time < cutoff || bytes > u64::from(settings.mib) * 1024 * 1024 {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_keeps_the_newest_complete_records() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        for name in [
            "1-oldold.jsonl",
            "90000000-xxxxxx.jsonl",
            "91000000-yyyyyy.jsonl",
            "unrelated.jsonl",
            ".record-abcdef",
        ] {
            fs::File::create(dir.join(name))
                .unwrap()
                .set_len(600_000)
                .unwrap();
        }
        let mut settings = Settings {
            project: None,
            days: 1,
            mib: 2,
        };
        prune(dir, 92_000_000, &settings).unwrap();
        assert!(!dir.join("1-oldold.jsonl").exists());
        assert!(dir.join("90000000-xxxxxx.jsonl").exists());
        settings.mib = 1;
        prune(dir, 92_000_000, &settings).unwrap();
        assert!(!dir.join("90000000-xxxxxx.jsonl").exists());
        assert!(dir.join("91000000-yyyyyy.jsonl").exists());
        assert!(dir.join("unrelated.jsonl").exists());
        assert!(dir.join(".record-abcdef").exists());
    }

    #[test]
    fn abandoned_and_oversize_runs_are_not_published() {
        let dir = tempfile::tempdir().unwrap();
        for len in [10, 2_000_000] {
            let settings = Settings {
                project: None,
                days: 1,
                mib: 1,
            };
            let (tx, rx) = mpsc::sync_channel(1);
            let header = Event::Start {
                schema: SCHEMA,
                timestamp_ms: 1,
                project: None,
                command: "x".repeat(len),
                machine: String::new(),
            };
            if len > 10 {
                tx.send(Event::End {
                    health: None,
                    success: true,
                    dropped: 0,
                    elapsed_us: 0,
                })
                .unwrap();
            }
            drop(tx);
            assert_eq!(
                record(dir.path(), 1, settings, header, rx).is_err(),
                len > 10
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }
}
