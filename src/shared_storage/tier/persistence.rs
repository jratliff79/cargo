//! Best-effort persistence for a single build, including any exclusive retry.
//!
//! One coordinator establishes the tier and forks connections on demand.
//! Local publication records a small intent
//! before notifying it. The manifest digest commits to the complete set of
//! members, so neither the channel nor the outbox needs to hold open files.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::ensure;
use cargo_util::paths;
#[cfg(test)]
use itertools::Itertools;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};

use super::config::Destination;
use super::directory::Directory;
use super::{Blob, Fetch, Publication, Root};
use super::{Candidate, ContentHash, Index, LookupKey, MAX_CANDIDATES, Tier, fetch, publish};
use crate::shared_storage::read_limited;
use crate::shared_storage::store::Store;
use crate::{CargoResult, GlobalContext};

const PREFETCH: Duration = Duration::from_millis(250);
const FLUSH: Duration = Duration::from_millis(500);
// Only fixed-size intents are durable. Even a full outbox has at most
// two MiB of intent data per writer, independent of payload sizes.
const MAX_PENDING: usize = 4096;
// Bound the priority indexes independently of the size of the unit graph.
// The remaining keys stay in discovery order in the planner's allocation.
const MAX_KEYS: usize = 4096;
const LOOKUP_BATCH: usize = 128;
/// Hand the first few results back before starting the scheduler. Later
/// results are useful only if they arrive before their command starts.
const INITIAL_LOOKUPS: usize = 4;
const MAX_READERS: usize = 4;
const MAX_WRITERS: usize = 4;
const MAX_UPLOADED: usize = 4096;
const CHANNEL: usize = 32;

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Intent {
    key: LookupKey,
    entry: ContentHash,
    candidate: ContentHash,
    // The filename hashes the entire record. A fresh schedule must not
    // share a pathname with an earlier delivery, even for identical bytes:
    // another process may already be about to unlink that record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<[u8; 16]>,
}

impl Intent {
    fn candidate_digest(candidate: &Candidate) -> CargoResult<ContentHash> {
        Ok(ContentHash::of_bytes(&serde_json::to_vec(candidate)?))
    }

    fn new(key: LookupKey, candidate: &Candidate) -> CargoResult<Self> {
        Ok(Self {
            key,
            entry: candidate.entry,
            candidate: Self::candidate_digest(candidate)?,
            generation: Some(rand::random()),
        })
    }
}

/// Replay requires the original manifest in its index. Reclaim stale intents
/// even for destinations that Cargo no longer contacts. The collector holds
/// the exclusive store lock, so there are no writers or retries in progress.
pub(in crate::shared_storage) fn collect_obsolete_intents(
    root: &Path,
    retained: &BTreeSet<(ContentHash, ContentHash)>,
    remove: &mut Vec<PathBuf>,
) -> CargoResult<()> {
    visit_intents(root, |intent, path| {
        if !retained.contains(&(intent.key.as_hash(), intent.entry)) {
            remove.push(path);
        }
    })
}

pub(in crate::shared_storage) fn pending_uploads(root: &Path) -> CargoResult<usize> {
    let mut count = 0;
    visit_intents(root, |_, _| count += 1)?;
    Ok(count)
}

// Older workers scan only .json and discard records with unknown fields.
// Keep their pending work readable without exposing new generations to them.
fn is_intent(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext == "json" || ext == "pending")
}

fn visit_intents(root: &Path, mut visit: impl FnMut(Intent, PathBuf)) -> CargoResult<()> {
    let dir = root.join(".outbox");
    if !dir.try_exists()? {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(&dir)
        .follow_root_links(false)
        .min_depth(2)
        .max_depth(2)
    {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type().is_file()
            || !is_intent(path)
            || path
                .parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .is_none_or(|s| ContentHash::from_hex(s).is_err())
        {
            continue;
        }
        let bytes = match read_limited(path, 512) {
            Err(e) if e.kind() == io::ErrorKind::InvalidData => continue,
            result => result?,
        };
        if let Ok(intent) = serde_json::from_slice::<Intent>(&bytes)
            && path.file_stem() == Some(ContentHash::of_bytes(&bytes).to_hex().as_str().as_ref())
        {
            visit(intent, entry.into_path());
        }
    }
    Ok(())
}

#[derive(Default)]
enum Turn {
    #[default]
    Fresh,
    Recovered,
}

#[derive(Default)]
enum Window {
    #[default]
    Complete,
    Partial,
}

#[derive(Default)]
struct Backlog {
    // Includes in-flight and deferred entries. A peer may create the
    // same intent after our scan without ever delivering it.
    owned: BTreeSet<PathBuf>,
    fresh: VecDeque<PathBuf>,
    recovered: VecDeque<PathBuf>,
    turn: Turn,
    window: Window,
}

impl Backlog {
    fn scan(dir: &Path) -> io::Result<Self> {
        let mut recovered = VecDeque::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if is_intent(&path) {
                recovered.push_back(path);
                if recovered.len() > MAX_PENDING {
                    break;
                }
            }
        }
        // Vary the first retry across short commands, including when one
        // permanently unavailable item sits at the head of the directory.
        recovered.make_contiguous().shuffle(&mut rand::rng());
        let window = if recovered.len() > MAX_PENDING {
            recovered.truncate(MAX_PENDING);
            Window::Partial
        } else {
            Window::Complete
        };
        Ok(Self {
            recovered,
            window,
            ..Self::default()
        })
    }

    fn track_recovered(mut self) -> Self {
        self.owned.extend(self.recovered.iter().cloned());
        self
    }

    fn len(&self) -> usize {
        self.fresh.len() + self.recovered.len()
    }

    fn pop(&mut self) -> Option<PathBuf> {
        let path = match self.turn {
            Turn::Fresh => self
                .fresh
                .pop_front()
                .or_else(|| self.recovered.pop_front()),
            Turn::Recovered => self
                .recovered
                .pop_front()
                .or_else(|| self.fresh.pop_front()),
        };
        self.turn = match self.turn {
            Turn::Fresh => Turn::Recovered,
            Turn::Recovered => Turn::Fresh,
        };
        path
    }
}

struct Outbox {
    dir: PathBuf,
    repository: ContentHash,
    pending: AtomicUsize,
    ready: Mutex<Backlog>,
    // The stripes cover only this process. Conditional writes still
    // protect against other clients and repository replacement.
    publishers: [Mutex<()>; 64],
}

impl Outbox {
    fn open(store: &Store, destination: &Path, repository: ContentHash) -> CargoResult<Self> {
        let mut id = blake3::Hasher::new();
        id.update(b"cargo-storage-outbox-v1");
        id.update(repository.to_hex().as_str().as_bytes());
        id.update(paths::path2bytes(destination)?.as_ref());
        let dir = store
            .layout
            .root
            .join(".outbox")
            .join(id.finalize().to_hex().as_str());
        paths::create_dir_all(&dir)?;
        let ready = Backlog::scan(&dir)?.track_recovered();
        Ok(Self {
            dir,
            repository,
            pending: AtomicUsize::new(ready.len()),
            publishers: std::array::from_fn(|_| Mutex::new(())),
            ready: Mutex::new(ready),
        })
    }

    fn record(&self, intent: &Intent) -> CargoResult<Option<PathBuf>> {
        let data = serde_json::to_vec(intent)?;
        ensure!(data.len() <= 512, "oversized upload intent");
        let path = self
            .dir
            .join(format!("{}.pending", ContentHash::of_bytes(&data)));
        {
            let mut ready = self.ready.lock().unwrap();
            if ready.owned.contains(&path) {
                return Ok(None);
            }
            ensure!(ready.owned.len() < MAX_PENDING, "storage outbox full");
            ready.owned.insert(path.clone());
            self.pending.fetch_add(1, Ordering::Relaxed);
        }
        // Reserve the slot before staging, but do not hold the queue lock
        // through file I/O. Adopt a peer's identical durable request.
        let persist = || -> CargoResult<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
            tmp.write_all(&data)?;
            match tmp.persist_noclobber(&path) {
                Ok(_) => Ok(()),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                Err(e) => Err(e.into()),
            }
        };
        persist().inspect_err(|_| self.release(&path))?;
        Ok(Some(path))
    }

    fn release(&self, path: &Path) {
        let mut ready = self.ready.lock().unwrap();
        if ready.owned.remove(path) {
            self.pending.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn next(&self) -> Option<PathBuf> {
        let mut ready = self.ready.lock().unwrap();
        if let Some(path) = ready.pop() {
            return Some(path);
        }
        // Multiple processes can collectively exceed one writer's window.
        // Only rescan after the previous window was fully acknowledged.
        // A failed item must never cause an unbounded retry loop.
        if matches!(ready.window, Window::Partial) && self.pending.load(Ordering::Relaxed) == 0 {
            let Ok(next) = Backlog::scan(&self.dir) else {
                self.pending.fetch_add(1, Ordering::Relaxed);
                return None;
            };
            self.pending.fetch_add(next.len(), Ordering::Relaxed);
            *ready = next.track_recovered();
            return ready.pop();
        }
        None
    }

    fn acknowledge(&self, path: &Path) {
        // A peer sharing the same home can acknowledge the very same file.
        if !fs::remove_file(path).is_err_and(|e| e.kind() != io::ErrorKind::NotFound) {
            self.release(path);
        }
    }

    fn replay(&self, tier: &mut dyn Tier, store: &Store, path: &Path) -> CargoResult<Delivery> {
        let bytes = match read_limited(path, 512) {
            Ok(bytes) => bytes,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                return Ok(Delivery::Obsolete);
            }
            Err(e) => return Err(e.into()),
        };
        let Ok(intent) = serde_json::from_slice::<Intent>(&bytes) else {
            return Ok(Delivery::Obsolete);
        };
        if path.file_stem() != Some(ContentHash::of_bytes(&bytes).to_hex().as_str().as_ref()) {
            return Ok(Delivery::Obsolete);
        }
        // A newer root may no longer contain this precise request. Never
        // publish a reread index with the closure of an older manifest.
        let mut hash = DefaultHasher::new();
        intent.key.hash(&mut hash);
        let stripe = hash.finish() as usize % self.publishers.len();
        let _guard = self.publishers[stripe].lock().unwrap();
        let current = store.current_index(intent.key)?;
        for candidate in current.candidates {
            if candidate.entry == intent.entry
                && Intent::candidate_digest(&candidate)? == intent.candidate
            {
                ensure!(
                    tier.repository()? == Some(self.repository),
                    "storage repository changed"
                );
                if let Err(error) = publish(tier, &store.layout, intent.key, candidate) {
                    // Provider errors can be transient too. Only discard when
                    // the local closure has actually been evicted.
                    let layout = &store.layout;
                    if !layout.manifest_path(intent.entry).try_exists()? {
                        return Ok(Delivery::Obsolete);
                    }
                    for hash in super::members(layout, intent.entry)? {
                        if !layout.object_path(hash).try_exists()? {
                            return Ok(Delivery::Obsolete);
                        }
                    }
                    return Err(error);
                }
                tracing::trace!(key = %intent.key, "storage publication acknowledged");
                return Ok(Delivery::Published);
            }
        }
        Ok(Delivery::Obsolete)
    }
}

enum Delivery {
    Published,
    Obsolete,
}

/// Break ties in discovery order. A newly runnable job can move before
/// speculative reads, but no key can be assigned to two connections.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Priority {
    cost: usize,
    order: Reverse<usize>,
    key: LookupKey,
}

#[derive(Default)]
struct Schedule {
    remaining: std::vec::IntoIter<LookupKey>,
    next_order: usize,
    pending: BTreeMap<LookupKey, Priority>,
    ranked: BTreeSet<Priority>,
    active: BTreeSet<LookupKey>,
}

impl Schedule {
    fn new(remaining: std::vec::IntoIter<LookupKey>) -> Self {
        let mut schedule = Self {
            remaining,
            ..Self::default()
        };
        schedule.fill();
        schedule
    }

    fn fill(&mut self) {
        for key in self.remaining.by_ref().take(MAX_KEYS - self.pending.len()) {
            let rank = Priority {
                key,
                cost: 0,
                order: Reverse(self.next_order),
            };
            self.next_order += 1;
            self.pending.insert(key, rank);
            self.ranked.insert(rank);
        }
    }

    fn prioritize(&mut self, key: LookupKey, cost: usize) {
        if let Some(rank) = self.pending.get_mut(&key)
            && rank.cost < cost
        {
            self.ranked.remove(rank);
            rank.cost = cost;
            self.ranked.insert(*rank);
        }
    }

    fn claim(&mut self) -> Option<LookupKey> {
        let key = self.ranked.pop_last()?.key;
        self.pending.remove(&key);
        self.fill();
        self.active.insert(key);
        Some(key)
    }
}

/// A lookup may serve multiple commands. Retire it only once every
/// consumer has obtained its outputs, including from a concurrent build.
#[derive(Default)]
struct Consumers {
    counts: BTreeMap<LookupKey, AtomicUsize>,
}

impl Consumers {
    fn register(&mut self, key: LookupKey) -> bool {
        let count = self.counts.entry(key).or_default().get_mut();
        *count += 1;
        *count == 1
    }

    fn finished(&self, key: LookupKey) {
        if let Some(users) = self.counts.get(&key) {
            let _ = users.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        }
    }
}

enum Work {
    Discover(SyncSender<()>),
    Fetch {
        consumers: Arc<Consumers>,
        keys: Vec<LookupKey>,
        readers: usize,
        interested: Box<dyn Fn(LookupKey, &Candidate) -> bool + Send + Sync>,
        deadline: Instant,
        reply: SyncSender<Ready>,
    },
    Publish,
}

struct Ready {
    key: LookupKey,
    index: Index,
}

impl Ready {
    fn import(self, store: &Store) {
        let entries = store.observer.as_ref().map(|_| {
            self.index
                .candidates
                .iter()
                .map(|c| c.entry)
                .collect::<Vec<_>>()
        });
        if store
            .edit_index(self.key, |local| {
                self.index.merge_newer_with_limit(local, MAX_CANDIDATES)
            })
            .is_err()
        {
            tracing::debug!(key = %self.key, "could not import shared storage index");
        } else {
            if let (Some(sink), Some(entries)) = (&store.observer, entries) {
                for entry in entries {
                    sink.send(crate::shared_storage::analysis::Event::Imported { entry });
                }
            }
            tracing::trace!(key = %self.key, "storage index imported");
        }
    }
}

#[derive(Debug, Default, Serialize)]
struct Totals {
    offered: usize,
    batches: usize,
    started: usize,
    empty: usize,
    filtered: usize,
    already_local: usize,
    incomplete: usize,
    failed_reads: usize,
    retired: usize,
    prefetched: usize,
    misses: usize,
    unavailable: usize,
    invalid: usize,
    rejected: usize,
    exhausted: usize,
    deadlines: usize,
    transient: usize,
    retries: usize,
    cancelled: usize,
    conflicts: usize,
    index_reads: usize,
    index_writes: usize,
    blob_reads: usize,
    blob_writes: usize,
    reused_uploads: usize,
    io_time: Duration,
    bytes_read: u64,
    bytes_written: u64,
    uploads: usize,
    obsolete: usize,
}

impl Totals {
    fn finish_reads(&mut self, worker: Option<std::thread::JoinHandle<Self>>) {
        if let Some(worker) = worker {
            match worker.join() {
                Ok(reads) => self.combine(reads),
                Err(_) => self.unavailable += 1,
            }
        }
    }

    fn combine(&mut self, other: Self) {
        self.offered += other.offered;
        self.conflicts += other.conflicts;
        self.index_writes += other.index_writes;
        self.blob_writes += other.blob_writes;
        self.bytes_written += other.bytes_written;
        self.uploads += other.uploads;
        self.retries += other.retries;
        self.reused_uploads += other.reused_uploads;
        self.obsolete += other.obsolete;
        self.batches += other.batches;
        self.started += other.started;
        self.empty += other.empty;
        self.filtered += other.filtered;
        self.already_local += other.already_local;
        self.incomplete += other.incomplete;
        self.retired += other.retired;
        self.failed_reads += other.failed_reads;
        self.prefetched += other.prefetched;
        self.misses += other.misses;
        self.unavailable += other.unavailable;
        self.invalid += other.invalid;
        self.rejected += other.rejected;
        self.exhausted += other.exhausted;
        self.deadlines += other.deadlines;
        self.transient += other.transient;
        self.cancelled += other.cancelled;
        self.index_reads += other.index_reads;
        self.blob_reads += other.blob_reads;
        self.io_time += other.io_time;
        self.bytes_read += other.bytes_read;
    }

    fn failure(&mut self, error: &anyhow::Error) {
        if let Some(failure) = error.downcast_ref::<super::ServiceError>() {
            match failure {
                super::ServiceError::Exhausted => self.exhausted += 1,
                super::ServiceError::Rejected => self.rejected += 1,
            }
            return;
        }
        use io::ErrorKind::{
            BrokenPipe, ConnectionAborted, ConnectionReset, Interrupted, TimedOut, WouldBlock,
        };
        match error.downcast_ref::<io::Error>().map(io::Error::kind) {
            Some(TimedOut) => self.deadlines += 1,
            Some(Interrupted) => self.cancelled += 1,
            Some(BrokenPipe | ConnectionAborted | ConnectionReset | WouldBlock) => {
                self.transient += 1
            }
            Some(io::ErrorKind::InvalidData) | None => self.invalid += 1,
            Some(_) => self.unavailable += 1,
        }
    }
}

/// The foreground wait is bounded independently of the lifetime of a build.
/// Speculative reads stop on cancellation, including between blob requests.
/// Publication can continue for a bounded time after the last command exits.
#[derive(Clone, Copy)]
enum Budget<'a> {
    Fetch {
        until: Option<Instant>,
        users: Option<&'a AtomicUsize>,
        cancelled: &'a OnceLock<()>,
    },
    Publish(&'a OnceLock<Instant>),
}

impl<'a> Budget<'a> {
    fn for_lookup(mut self, consumers: &'a Consumers, key: LookupKey) -> Self {
        if let Self::Fetch { users, .. } = &mut self {
            *users = consumers.counts.get(&key);
        }
        self
    }

    fn retired(self) -> bool {
        matches!(self, Self::Fetch { users: Some(count), .. } if count.load(Ordering::Relaxed) == 0)
    }

    fn expired(self, now: Instant) -> bool {
        match self {
            Self::Fetch {
                until, cancelled, ..
            } => self.retired() || cancelled.get().is_some() || until.is_some_and(|end| now >= end),
            Self::Publish(stop) => stop.get().is_some_and(|end| now >= *end),
        }
    }
}

#[derive(Default)]
struct Uploads {
    entries: Mutex<BTreeMap<Blob, Arc<Mutex<Upload>>>>,
}

#[derive(Default)]
enum Upload {
    #[default]
    Pending,
    Stored,
}

impl Uploads {
    /// Keep the map lock out of I/O. A failed attempt leaves the next
    /// caller free to supply the same blob from its own verified source.
    fn slot(&self, blob: Blob) -> Option<Arc<Mutex<Upload>>> {
        let mut entries = self.entries.lock().unwrap();
        if entries.len() == MAX_UPLOADED {
            return entries.get(&blob).cloned();
        }
        Some(entries.entry(blob).or_default().clone())
    }
}

/// Check the caller's deadline between members and retries, including when
/// one index references many manifests. Each operation opens at most one
/// staged payload. The connection also enforces its own I/O timeout.
struct Transfer<'a> {
    tier: &'a mut dyn Tier,
    totals: &'a mut Totals,
    uploaded: &'a Uploads,
    budget: Budget<'a>,
    operations: usize,
}

impl Transfer<'_> {
    fn call<T>(
        &mut self,
        operation: impl FnOnce(&mut dyn Tier) -> CargoResult<T>,
    ) -> CargoResult<T> {
        let now = Instant::now();
        if self.budget.expired(now) {
            return Err(io::Error::from(io::ErrorKind::TimedOut).into());
        }
        self.operations += 1;
        ensure!(
            self.operations <= 4096,
            "storage transfer exceeds item limit"
        );
        let result = operation(self.tier);
        self.totals.io_time += now.elapsed();
        result
    }
}

impl Tier for Transfer<'_> {
    fn check_read(&self) -> CargoResult<()> {
        if self.budget.expired(Instant::now()) {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        Ok(())
    }

    fn repository(&mut self) -> CargoResult<Option<ContentHash>> {
        self.call(|tier| tier.repository())
    }

    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch> {
        let result = self.call(|tier| tier.get(blob, into))?;
        self.totals.blob_reads += 1;
        self.totals.bytes_read += into.metadata()?.len();
        Ok(result)
    }

    fn put(&mut self, blob: Blob, source: &Path) -> CargoResult<()> {
        // Each replay first checks that the connection still identifies
        // this worker's repository. Only reuse acknowledged immutable puts.
        let slot = self.uploaded.slot(blob);
        let mut status = slot.as_ref().map(|slot| slot.lock().unwrap());
        if matches!(status.as_deref(), Some(Upload::Stored)) {
            self.totals.reused_uploads += 1;
            return Ok(());
        }
        let len = source.symlink_metadata()?.len();
        self.call(|tier| tier.put(blob, source))?;
        if let Some(status) = status.as_deref_mut() {
            *status = Upload::Stored;
        }
        self.totals.blob_writes += 1;
        self.totals.bytes_written += len;
        Ok(())
    }

    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>> {
        let root = self.call(|tier| tier.read(key))?;
        self.totals.index_reads += 1;
        if let Some(root) = &root {
            self.totals.bytes_read += root.bytes.len() as u64;
        }
        Ok(root)
    }

    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication> {
        let result = self.call(|tier| tier.replace(key, expected, bytes))?;
        self.totals.index_writes += 1;
        match result {
            Publication::Committed => self.totals.bytes_written += bytes.len() as u64,
            Publication::Conflict => self.totals.conflicts += 1,
        }
        Ok(result)
    }
}

pub(crate) struct Persistence {
    observer: Option<crate::shared_storage::analysis::Sink>,
    prefetch_timeout: Duration,
    queue: Mutex<Option<SyncSender<Work>>>,
    consumers: OnceLock<Arc<Consumers>>,
    unqueued: AtomicUsize,
    done: Mutex<Receiver<Totals>>,
    reads: Arc<Mutex<Schedule>>,
    outbox: Arc<OnceLock<Outbox>>,
    stop: Arc<OnceLock<Instant>>,
    cancelled: Arc<OnceLock<()>>,
}

impl Persistence {
    pub(crate) fn start(gctx: &GlobalContext, store: Arc<Store>) -> CargoResult<Option<Self>> {
        let prefetch_timeout =
            super::config::timeout(gctx, "prefetch-timeout-ms", PREFETCH, 10_000)?;
        let worker = match Destination::configured(gctx)? {
            Some(Destination::Directory(dir)) => {
                let path = dir.join("cargo").join("v1");
                let tier = Box::new(Directory::new(&path));
                Self::spawn(store, path, tier, prefetch_timeout)
            }
            #[cfg(unix)]
            Some(Destination::Service { endpoint, command }) if gctx.network_allowed() => {
                let tier = super::ipc::Client::new(
                    endpoint.clone(),
                    store.layout.staging.clone(),
                    command,
                    super::config::timeout(
                        gctx,
                        "request-timeout-ms",
                        super::ipc::DEFAULT_TIMEOUT,
                        5000,
                    )?,
                );
                Self::spawn(store, endpoint, Box::new(tier), prefetch_timeout)
            }
            _ => return Ok(None),
        };
        match worker {
            Ok(worker) => Ok(Some(worker)),
            Err(_) => {
                tracing::debug!("storage worker unavailable");
                Ok(None)
            }
        }
    }

    fn spawn(
        store: Arc<Store>,
        path: PathBuf,
        mut tier: Box<dyn Tier>,
        prefetch_timeout: Duration,
    ) -> CargoResult<Self> {
        let (tx, rx) = mpsc::sync_channel(CHANNEL);
        let (finish, done) = mpsc::sync_channel(1);
        let outbox = Arc::new(OnceLock::new());
        let stop = Arc::new(OnceLock::new());
        let cancelled = Arc::default();
        let reads = Arc::default();
        let observer = store.observer.clone();
        let worker = Worker {
            reads: Arc::clone(&reads),
            store,
            outbox: outbox.clone(),
            stop: stop.clone(),
            cancelled: Arc::clone(&cancelled),
            totals: Totals::default(),
            uploaded: Arc::default(),
        };
        std::thread::Builder::new()
            .name("cargo-storage".into())
            .spawn(move || {
                let totals = worker.run(tier.as_mut(), path, rx);
                let _ = finish.send(totals);
            })?;
        Ok(Self {
            observer,
            reads,
            prefetch_timeout,
            queue: Mutex::new(Some(tx)),
            consumers: OnceLock::new(),
            unqueued: AtomicUsize::new(0),
            done: Mutex::new(done),
            outbox,
            stop,
            cancelled,
        })
    }

    pub(crate) fn completed(&self, key: LookupKey) {
        if let Some(consumers) = self.consumers.get() {
            consumers.finished(key);
        }
    }

    pub(crate) fn reading(&self, key: LookupKey) -> bool {
        self.cancelled.get().is_none() && self.reads.lock().unwrap().active.contains(&key)
    }

    pub(crate) fn prioritize(&self, key: LookupKey, cost: usize) {
        self.reads.lock().unwrap().prioritize(key, cost);
    }

    pub(crate) fn cancel_prefetch(&self) {
        let _ = self.cancelled.set(());
    }

    pub(crate) fn prefetch(&self, store: &Store, keys: impl Iterator<Item = LookupKey>) {
        self.prefetch_matching(store, keys, 1, |_, _| true);
    }

    /// Filter before moving any payload. The consumer still rechecks all
    /// predicates after local admission, including the ones used here.
    pub(crate) fn prefetch_matching(
        &self,
        store: &Store,
        keys: impl Iterator<Item = LookupKey>,
        jobs: u32,
        interested: impl Fn(LookupKey, &Candidate) -> bool + Send + Sync + 'static,
    ) {
        let deadline = Instant::now() + self.prefetch_timeout;
        let mut consumers = Consumers::default();
        let keys: Vec<_> = keys.filter(|&key| consumers.register(key)).collect();
        let consumers = Arc::new(consumers);
        // Even a small graph can have a tail after a slow handshake.
        let _ = self.consumers.set(consumers.clone());
        let (reply, results) = mpsc::sync_channel(0);
        let task = Work::Fetch {
            consumers,
            keys,
            readers: (jobs as usize).clamp(1, MAX_READERS),
            interested: Box::new(interested),
            deadline,
            reply,
        };
        if self
            .queue
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|tx| tx.try_send(task).is_err())
        {
            return;
        }
        while let Ok(ready) =
            results.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if Instant::now() >= deadline {
                break;
            }
            ready.import(store);
        }
    }

    /// A write-only invocation may have no preceding fetch to establish
    /// the destination. Respect the remaining publication budget.
    pub(crate) fn discover(&self, wait: Option<Duration>) {
        if self.outbox.get().is_some() {
            return;
        }
        let (reply, ready) = mpsc::sync_channel(1);
        if let Some(tx) = self.queue.lock().unwrap().as_ref()
            && tx.try_send(Work::Discover(reply)).is_ok()
        {
            let _ = ready.recv_timeout(wait.unwrap_or(self.prefetch_timeout));
        }
    }

    pub(crate) fn schedule(&self, key: LookupKey, candidate: &Candidate) -> CargoResult<()> {
        self.enqueue(key, candidate).inspect_err(|_| {
            self.unqueued.fetch_add(1, Ordering::Relaxed);
        })
    }

    fn enqueue(&self, key: LookupKey, candidate: &Candidate) -> CargoResult<()> {
        let outbox = self
            .outbox
            .get()
            .ok_or_else(|| anyhow::anyhow!("storage destination unavailable or read-only"))?;
        if let Some(path) = outbox.record(&Intent::new(key, candidate)?)? {
            tracing::trace!(%key, "storage publication queued");
            // Wake the worker only on the transition to nonempty. A full
            // channel already guarantees a wakeup. The durable intent
            // survives shutdown even if no more messages are processed.
            let mut ready = outbox.ready.lock().unwrap();
            ready.fresh.push_back(path);
            if ready.len() == 1
                && let Some(tx) = self.queue.lock().unwrap().as_ref()
            {
                let _ = tx.try_send(Work::Publish);
            }
        }
        Ok(())
    }

    pub(crate) fn finish_best_effort(&self) {
        let _ = self.finish(FLUSH);
    }

    /// Close after all producers have finished. The explicit completion
    /// check runs outside unit locks and before a caller can exec a binary.
    pub(crate) fn finish(&self, wait: Duration) -> CargoResult<()> {
        let started = Instant::now();
        self.cancel_prefetch();
        if self.stop.set(started + wait).is_err() {
            return Ok(());
        }
        // A standalone flush may have no preceding fetch or schedule.
        // If the channel is full, any queued message also drains the outbox.
        if let Some(tx) = self.queue.lock().unwrap().take() {
            let _ = tx.try_send(Work::Publish);
        }
        let totals = self
            .done
            .lock()
            .unwrap()
            .recv_timeout(wait.saturating_sub(started.elapsed()));
        let pending = self
            .outbox
            .get()
            .map_or(0, |queue| queue.pending.load(Ordering::Relaxed));
        let unqueued = self.unqueued.load(Ordering::Relaxed);
        tracing::debug!(?totals, pending, unqueued, elapsed = ?started.elapsed(), "storage flush");
        if let Some(sink) = &self.observer {
            sink.send(crate::shared_storage::analysis::Event::Transfer {
                totals: totals
                    .as_ref()
                    .ok()
                    .and_then(|v| serde_json::to_value(v).ok()),
                pending,
                unqueued,
                flush_us: crate::shared_storage::analysis::micros(started.elapsed()),
            });
        }
        // Use a separate target so collecting counters doesn't require logs
        // that include paths, lookup keys or package names.
        tracing::debug!(
            target: "cargo::storage_summary",
            "storage-summary-v1 {}",
            serde_json::json!({
                "pending": pending,
                "unqueued": unqueued,
                "writable": self.outbox.get().is_some(),
                "totals": totals.as_ref().ok(),
            })
        );
        ensure!(
            totals.is_ok(),
            "storage publication did not finish within {} seconds",
            wait.as_secs_f64()
        );
        ensure!(
            self.outbox.get().is_some(),
            "storage destination unavailable or read-only"
        );
        ensure!(
            pending == 0 && unqueued == 0,
            "storage publication incomplete ({pending} pending, {unqueued} could not be queued)"
        );
        Ok(())
    }
}

impl Drop for Persistence {
    fn drop(&mut self) {
        self.finish_best_effort();
    }
}

/// Readers share the admission predicate and cancellation signal. Each
/// connection keeps its own file handles and per-operation timeouts.
/// Compare like batches. A batch of absent keys has no byte rate and
/// should not be compared with a batch that delivered actual artifacts.
struct ReadSample {
    latency: Duration,
    bytes_per_sec: f64,
}

struct ReadConcurrency {
    limit: usize,
    current: usize,
    previous: Option<ReadSample>,
}

impl ReadConcurrency {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            current: limit,
            previous: None,
        }
    }

    fn observe(&mut self, totals: &Totals, elapsed: Duration) {
        let calls = totals.index_reads + totals.blob_reads + totals.failed_reads;
        if calls == 0 || elapsed.is_zero() {
            return;
        }
        let sample = ReadSample {
            latency: totals.io_time / calls as u32,
            bytes_per_sec: totals.bytes_read as f64 / elapsed.as_secs_f64(),
        };
        let slowing = self.previous.as_ref().is_some_and(|last| {
            sample.bytes_per_sec > 0.0
                && sample.bytes_per_sec < last.bytes_per_sec * 0.8
                && sample.latency > last.latency * 2
        });
        // Leave headroom for publication and other builds before the
        // connection timeout. Recover additively with a lower threshold
        // to avoid oscillating around one latency boundary.
        if totals.failed_reads * 8 >= totals.started.max(1)
            || sample.latency >= Duration::from_millis(50)
            || slowing
        {
            self.current = (self.current / 2).max(1);
        } else if totals.failed_reads == 0 && sample.latency < Duration::from_millis(25) {
            self.current = (self.current + 1).min(self.limit);
        }
        tracing::trace!(readers = self.current, latency = ?sample.latency,
            bytes_per_second = sample.bytes_per_sec, "storage read capacity");
        self.previous = Some(sample);
    }
}

struct Lookups<'a> {
    consumers: &'a Consumers,
    store: &'a Store,
    interested: &'a (dyn Fn(LookupKey, &Candidate) -> bool + Sync),
    budget: Budget<'a>,
}

impl Lookups<'_> {
    fn expired(&self) -> bool {
        self.budget.expired(Instant::now())
    }

    fn read(
        &self,
        tier: &mut dyn Tier,
        mut keys: impl Iterator<Item = LookupKey>,
        reply: Option<&SyncSender<Ready>>,
        totals: &mut Totals,
    ) {
        let uploaded = Uploads::default();
        while !self.expired()
            && let Some(key) = keys.next()
        {
            let budget = self.budget.for_lookup(self.consumers, key);
            if budget.retired() {
                totals.retired += 1;
                continue;
            }
            let mut transfer = Transfer {
                tier,
                totals,
                uploaded: &uploaded,
                budget,
                operations: 0,
            };
            transfer.totals.started += 1;
            tracing::trace!(%key, "storage lookup started");
            match fetch(&mut transfer, self.store, key, self.interested) {
                _ if budget.retired() => {
                    totals.retired += 1;
                }
                _ if self.expired() => {
                    totals.cancelled += 1;
                    break;
                }
                Ok(result) => {
                    totals.filtered += result.filtered;
                    totals.already_local += result.local;
                    totals.incomplete += result.incomplete;
                    if result.index.candidates.is_empty() {
                        if result.filtered + result.local + result.incomplete == 0 {
                            totals.empty += 1;
                        }
                        tracing::trace!(%key, filtered = result.filtered, local = result.local,
                            incomplete = result.incomplete, "storage lookup missed");
                        totals.misses += 1;
                        continue;
                    }
                    let ready = Ready {
                        key,
                        index: result.index,
                    };
                    if let Some(reply) = reply {
                        if reply.send(ready).is_err() {
                            totals.cancelled += 1;
                            break;
                        }
                    } else {
                        ready.import(self.store);
                    }
                    totals.prefetched += 1;
                }
                Err(error) => {
                    totals.failed_reads += 1;
                    totals.failure(&error);
                    tracing::debug!(%key, "storage lookup failed");
                }
            }
        }
    }

    /// Check source predicates and verify incoming bytes independently.
    /// A slow artifact cannot hold up a ready result on another connection.
    /// Only the caller imports indexes under the foreground deadline.
    fn foreground(
        &self,
        tier: &mut dyn Tier,
        keys: &mut std::vec::IntoIter<LookupKey>,
        readers: usize,
        reply: &SyncSender<Ready>,
        totals: &mut Totals,
    ) {
        let n = keys.len().min(INITIAL_LOOKUPS);
        if n <= 1 || readers == 1 {
            self.read(tier, keys.by_ref().take(n), Some(reply), totals);
            return;
        }
        let first = &keys.as_slice()[..n];
        let next = AtomicUsize::new(0);
        self.parallel(tier, readers.min(n), totals, |reader, stats| {
            let assigned =
                std::iter::from_fn(|| first.get(next.fetch_add(1, Ordering::Relaxed)).copied());
            self.read(reader, assigned, Some(reply), stats);
        });
        let consumed = next.into_inner().min(n);
        if consumed != 0 {
            keys.nth(consumed - 1);
        }
    }

    fn background(
        &self,
        tier: &mut dyn Tier,
        schedule: &Mutex<Schedule>,
        count: usize,
        readers: usize,
        totals: &mut Totals,
    ) {
        let next = AtomicUsize::new(0);
        let claim = || {
            if next.fetch_add(1, Ordering::Relaxed) >= count {
                return None;
            }
            schedule.lock().unwrap().claim()
        };
        let run = |reader: &mut dyn Tier, totals: &mut Totals| {
            while !self.expired()
                && let Some(key) = claim()
            {
                self.read(reader, std::iter::once(key), None, totals);
                schedule.lock().unwrap().active.remove(&key);
            }
        };
        self.parallel(tier, readers.min(count), totals, run);
    }

    fn parallel(
        &self,
        tier: &mut dyn Tier,
        readers: usize,
        totals: &mut Totals,
        run: impl Fn(&mut dyn Tier, &mut Totals) + Sync,
    ) {
        let run = &run;
        std::thread::scope(|scope| {
            let mut helpers = Vec::new();
            for _ in 1..readers {
                let Some(mut reader) = tier.fork() else {
                    break;
                };
                let worker = std::thread::Builder::new().name("cargo-storage-read".into());
                let Ok(handle) = worker.spawn_scoped(scope, move || {
                    let mut stats = Totals::default();
                    run(reader.as_mut(), &mut stats);
                    stats
                }) else {
                    break;
                };
                helpers.push(handle);
            }
            run(tier, totals);
            for helper in helpers {
                match helper.join() {
                    Ok(stats) => totals.combine(stats),
                    Err(_) => totals.unavailable += 1,
                }
            }
        });
    }
}

struct Publisher {
    wake: SyncSender<()>,
    handle: std::thread::JoinHandle<Totals>,
}

struct Worker {
    store: Arc<Store>,
    reads: Arc<Mutex<Schedule>>,
    outbox: Arc<OnceLock<Outbox>>,
    stop: Arc<OnceLock<Instant>>,
    cancelled: Arc<OnceLock<()>>,
    totals: Totals,
    uploaded: Arc<Uploads>,
}

impl Worker {
    fn expired(&self) -> bool {
        self.stop
            .get()
            .is_some_and(|deadline| Instant::now() >= *deadline)
    }

    fn run(mut self, tier: &mut dyn Tier, path: PathBuf, rx: Receiver<Work>) -> Totals {
        if let Ok(Some(id)) = tier.repository()
            && let Ok(outbox) = Outbox::open(&self.store, &path, id)
        {
            let _ = self.outbox.set(outbox);
        }
        let mut publishers = Vec::new();
        let mut background = None;
        // Admission has priority over retries from an earlier process.
        for message in rx {
            if self.expired() {
                break;
            }
            match message {
                Work::Fetch {
                    consumers,
                    keys,
                    interested,
                    readers,
                    deadline,
                    reply,
                } => {
                    self.totals.finish_reads(background.take());
                    self.totals.offered += keys.len();
                    let batch = Lookups {
                        consumers: &consumers,
                        store: &self.store,
                        budget: Budget::Fetch {
                            until: Some(deadline),
                            users: None,
                            cancelled: &self.cancelled,
                        },
                        interested: &interested,
                    };
                    let mut keys = keys.into_iter();
                    batch.foreground(tier, &mut keys, readers, &reply, &mut self.totals);
                    // Unstarted foreground lookups are still useful after
                    // the planner has stopped waiting.
                    let count = keys.len();
                    if count != 0 {
                        *self.reads.lock().unwrap() = Schedule::new(keys);
                    }
                    // Release the planner. No writer or jobserver slot waits on the tail.
                    drop(reply);
                    // Only build graphs have a tail. Source requests use one
                    // key and stay on the established connection. The reader
                    // inherits the repository identity but cannot start a service.
                    if count != 0
                        && let Some(mut reader) = tier.fork()
                    {
                        let store = self.store.clone();
                        let cancelled = self.cancelled.clone();
                        let reads = self.reads.clone();
                        let handle = std::thread::Builder::new()
                            .name("cargo-storage-prefetch".into())
                            .spawn(move || {
                                let batch = Lookups {
                                    consumers: &consumers,
                                    store: &store,
                                    budget: Budget::Fetch {
                                        until: None,
                                        users: None,
                                        cancelled: &cancelled,
                                    },
                                    interested: &interested,
                                };
                                let mut totals = Totals::default();
                                let mut capacity = ReadConcurrency::new(readers);
                                for start in (0..count).step_by(LOOKUP_BATCH) {
                                    if batch.expired() {
                                        break;
                                    }
                                    let mut stats = Totals::default();
                                    let start_time = Instant::now();
                                    totals.batches += 1;
                                    batch.background(
                                        reader.as_mut(),
                                        &reads,
                                        (count - start).min(LOOKUP_BATCH),
                                        capacity.current,
                                        &mut stats,
                                    );
                                    capacity.observe(&stats, start_time.elapsed());
                                    totals.combine(stats);
                                }
                                totals
                            });
                        match handle {
                            Ok(handle) => background = Some(handle),
                            Err(_) => self.totals.unavailable += 1,
                        }
                    }
                }
                Work::Discover(reply) => {
                    let _ = reply.try_send(());
                }
                Work::Publish => {}
            }
            // More work may have arrived during the last upload. Recheck
            // demand after every delivery, even if the wakeup was coalesced.
            while !self.expired()
                && let Some(queue) = self.outbox.get()
                && let Some(path) = queue.next()
            {
                let count = queue.ready.lock().unwrap().len().min(MAX_WRITERS - 1);
                for slot in 0..count {
                    if slot == publishers.len() {
                        let Some(publisher) = self.publisher(tier) else {
                            break;
                        };
                        publishers.push(publisher);
                    }
                    let _ = publishers[slot].wake.try_send(());
                }
                self.deliver(tier, &path);
            }
        }
        for Publisher { wake, handle } in publishers {
            drop(wake);
            match handle.join() {
                Ok(totals) => self.totals.combine(totals),
                Err(_) => self.totals.unavailable += 1,
            }
        }
        self.totals.finish_reads(background);
        self.totals
    }

    fn publisher(&self, tier: &dyn Tier) -> Option<Publisher> {
        let mut connection = tier.fork()?;
        let (wake, rx) = mpsc::sync_channel(1);
        let mut worker = Worker {
            store: self.store.clone(),
            reads: self.reads.clone(),
            outbox: self.outbox.clone(),
            stop: self.stop.clone(),
            cancelled: self.cancelled.clone(),
            totals: Totals::default(),
            uploaded: self.uploaded.clone(),
        };
        let handle = std::thread::Builder::new()
            .name("cargo-storage-publish".into())
            .spawn(move || {
                for () in rx {
                    worker.drain(connection.as_mut());
                }
                worker.totals
            })
            .ok()?;
        Some(Publisher { wake, handle })
    }

    fn drain(&mut self, tier: &mut dyn Tier) {
        while !self.expired()
            && let Some(path) = self.outbox.get().and_then(Outbox::next)
        {
            self.deliver(tier, &path);
        }
    }

    fn deliver(&mut self, tier: &mut dyn Tier, path: &Path) {
        let Some(outbox) = self.outbox.get() else {
            return;
        };
        let mut transfer = Transfer {
            tier,
            totals: &mut self.totals,
            uploaded: &self.uploaded,
            budget: Budget::Publish(&self.stop),
            operations: 0,
        };
        // Replay from the intent, never from a stale conditional write.
        // A lost response requires a fresh membership and root check.
        let mut delays = [5, 20].into_iter().map(Duration::from_millis);
        let result = loop {
            match outbox.replay(&mut transfer, &self.store, path) {
                Err(error) if super::retryable(&error) => {
                    let Some(delay) = delays.next() else {
                        break Err(error);
                    };
                    if transfer.budget.expired(Instant::now() + delay) {
                        break Err(error);
                    }
                    transfer.totals.failure(&error);
                    transfer.totals.retries += 1;
                    std::thread::sleep(delay);
                }
                result => break result,
            }
        };
        match result {
            Ok(Delivery::Published) => self.totals.uploads += 1,
            Ok(Delivery::Obsolete) => self.totals.obsolete += 1,
            Err(error) => {
                self.totals.failure(&error);
                tracing::debug!("storage upload deferred");
                return;
            }
        }
        outbox.acknowledge(path);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::candidate;
    use super::*;

    #[test]
    fn foreground_expiry_does_not_cancel_an_active_build() {
        let now = Instant::now();
        let cancelled = OnceLock::new();
        let foreground = Budget::Fetch {
            until: Some(now + PREFETCH),
            users: None,
            cancelled: &cancelled,
        };
        let background = Budget::Fetch {
            until: None,
            users: None,
            cancelled: &cancelled,
        };
        let later = now + Duration::from_secs(30);
        assert!(foreground.expired(later));
        assert!(!background.expired(later));
        cancelled.set(()).unwrap();
        assert!(background.expired(later));
        let stop = OnceLock::new();
        let writer = Budget::Publish(&stop);
        assert!(!writer.expired(later));
        stop.set(now + FLUSH).unwrap();
        assert!(writer.expired(later));
    }

    #[test]
    fn service_outages_do_not_count_as_corrupt_data() {
        let mut part = Totals::default();
        part.failure(&super::super::ServiceError::Exhausted.into());
        part.failure(&super::super::ServiceError::Rejected.into());
        part.failure(&io::Error::from(io::ErrorKind::TimedOut).into());
        part.failure(&io::Error::from(io::ErrorKind::ConnectionReset).into());
        part.failure(&io::Error::from(io::ErrorKind::ConnectionRefused).into());
        let mut totals = Totals::default();
        totals.combine(part);
        assert_eq!(totals.invalid, 0);
        assert_eq!(totals.exhausted, 1);
        assert_eq!(totals.rejected, 1);
        assert_eq!(totals.deadlines, 1);
        assert_eq!(totals.unavailable, 1);
        assert_eq!(totals.transient, 1);
    }

    #[test]
    fn cancelled_prefetch_installs_only_immutable_data() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Arc::new(Store::open(&tmp.path().join("consumer"))?);
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&source, b"payload");
        publish(&mut remote, &source.layout, key, item)?;

        let worker = Worker {
            store: store.clone(),
            reads: Arc::default(),
            outbox: Arc::default(),
            stop: Arc::default(),
            cancelled: Arc::default(),
            totals: Totals::default(),
            uploaded: Arc::default(),
        };
        let (queue, rx) = mpsc::sync_channel(1);
        let (reply, results) = mpsc::sync_channel(0);
        queue
            .try_send(Work::Fetch {
                consumers: Arc::default(),
                keys: vec![key],
                readers: 1,
                interested: Box::new(|_, _| true),
                deadline: Instant::now() + Duration::from_secs(30),
                reply,
            })
            .unwrap();
        drop(queue);
        // The caller stopped waiting while the transfer was queued.
        drop(results);
        let totals = worker.run(&mut remote, path, rx);
        assert_eq!(totals.prefetched, 0);
        assert_eq!(totals.cancelled, 1);
        assert!(store.object_present(ContentHash::of_bytes(b"payload")));
        assert!(store.current_index(key)?.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn background_groups_consider_keys_beyond_the_first_batch() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("remote");
        let mut tier = Directory::new(&path);
        let count = INITIAL_LOOKUPS + 2 * LOOKUP_BATCH + 1;
        let keys = (0..count)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let (queue, rx) = mpsc::sync_channel(1);
        let (reply, _results) = mpsc::sync_channel(0);
        queue
            .try_send(Work::Fetch {
                consumers: Arc::default(),
                keys,
                readers: 1,
                interested: Box::new(|_, _| true),
                // Simulate a caller that has already stopped waiting.
                deadline: Instant::now(),
                reply,
            })
            .unwrap();
        drop(queue);
        let worker = Worker {
            store,
            reads: Arc::default(),
            outbox: Arc::default(),
            stop: Arc::default(),
            cancelled: Arc::default(),
            totals: Totals::default(),
            uploaded: Arc::default(),
        };
        let totals = worker.run(&mut tier, path, rx);
        assert_eq!(totals.batches, 3);
        assert_eq!(totals.index_reads, count);
        Ok(())
    }

    #[test]
    fn newly_ready_keys_overtake_speculative_reads_once() {
        let keys = [0, 1, 2, 3].map(|n| LookupKey::from_hash(ContentHash::of_bytes(&[n])));
        let mut schedule = Schedule::new(Vec::from(keys).into_iter());
        schedule.prioritize(keys[2], 5);
        schedule.prioritize(keys[3], 9);
        schedule.prioritize(keys[3], 3);
        assert_eq!(schedule.claim(), Some(keys[3]));
        schedule.prioritize(keys[3], 42);
        assert_eq!(schedule.claim(), Some(keys[2]));
        assert_eq!(schedule.claim(), Some(keys[0]));
        assert_eq!(schedule.claim(), Some(keys[1]));
        assert!(schedule.claim().is_none());
    }

    #[test]
    fn reprioritizing_a_full_queue_never_duplicates_work() {
        let keys: Vec<_> = (0..MAX_KEYS)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let mut schedule = Schedule::new(keys.clone().into_iter());
        let mut observed = BTreeSet::new();
        for &key in keys.iter().rev() {
            schedule.prioritize(key, usize::MAX);
            assert_eq!(schedule.claim(), Some(key));
            assert!(observed.insert(key));
            schedule.prioritize(key, 1);
        }
        assert_eq!(observed.len(), MAX_KEYS);
        assert!(schedule.claim().is_none());
    }

    #[test]
    fn bounded_rankings_replenish_beyond_the_first_window() {
        let keys: Vec<_> = (0..(2 * MAX_KEYS + 3))
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let mut schedule = Schedule::new(keys.clone().into_iter());
        for expected in keys {
            assert!(schedule.ranked.len() <= MAX_KEYS);
            assert_eq!(schedule.claim(), Some(expected));
            schedule.active.remove(&expected);
        }
        assert!(schedule.claim().is_none());
        assert!(schedule.pending.is_empty());
    }

    #[test]
    fn last_consumer_retires_a_lookup_between_members() {
        let mut consumers = Consumers::default();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"shared"));
        assert!(consumers.register(key));
        assert!(!consumers.register(key));
        let cancelled = OnceLock::new();
        let budget = Budget::Fetch {
            until: None,
            cancelled: &cancelled,
            users: None,
        }
        .for_lookup(&consumers, key);
        consumers.finished(key);
        assert!(!budget.expired(Instant::now()));
        consumers.finished(key);
        assert!(budget.retired());
        assert!(budget.expired(Instant::now()));
        assert!(cancelled.get().is_none());
    }

    #[test]
    fn reader_pressure_reduces_concurrency_and_recovers_gradually() {
        let mut capacity = ReadConcurrency::new(4);
        let mut stats = Totals {
            started: 100,
            index_reads: 100,
            io_time: Duration::from_millis(100),
            bytes_read: 8192,
            ..Totals::default()
        };
        capacity.observe(&stats, Duration::from_millis(30));
        assert_eq!(capacity.current, 4);
        stats.io_time = Duration::from_millis(350);
        capacity.observe(&stats, Duration::from_millis(120));
        assert_eq!(capacity.current, 2);
        stats.failed_reads = 20;
        capacity.observe(&stats, Duration::from_secs(1));
        assert_eq!(capacity.current, 1);
        stats.failed_reads = 0;
        stats.io_time = Duration::from_secs(3);
        capacity.observe(&stats, Duration::from_secs(3));
        assert_eq!(capacity.current, 1);
        stats.io_time = Duration::from_millis(100);
        for expected in [2, 3, 4, 4] {
            capacity.observe(&stats, Duration::from_millis(30));
            assert_eq!(capacity.current, expected);
        }
    }

    #[test]
    fn foreground_returns_verified_dependencies_once_and_preserves_the_tail() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut tier = Directory::new(&tmp.path().join("remote"));
        let keys: Vec<_> = (0..INITIAL_LOOKUPS + 1)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        for (n, &key) in keys.iter().enumerate() {
            publish(
                &mut tier,
                &source.layout,
                key,
                candidate(&source, &n.to_le_bytes()),
            )?;
        }
        let batch = Lookups {
            consumers: &Consumers::default(),
            store: &store,
            interested: &|_, _| true,
            budget: Budget::Fetch {
                until: None,
                users: None,
                cancelled: &OnceLock::new(),
            },
        };
        let mut remaining = keys.clone().into_iter();
        let (tx, rx) = mpsc::sync_channel(INITIAL_LOOKUPS);
        let mut totals = Totals::default();
        batch.foreground(&mut tier, &mut remaining, MAX_READERS, &tx, &mut totals);
        assert_eq!(totals.prefetched, INITIAL_LOOKUPS);
        assert_eq!(remaining.as_slice(), &keys[INITIAL_LOOKUPS..]);
        let got: BTreeSet<_> = rx.try_iter().map(|ready| ready.key).collect();
        assert_eq!(got, keys[..INITIAL_LOOKUPS].iter().copied().collect());
        Ok(())
    }

    #[test]
    fn competing_consumers_reach_a_late_key_without_requesting_retired_work() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let path = tmp.path().join("remote");
        let mut tier = Directory::new(&path);
        let store = Store::open(&tmp.path().join("local"))?;
        let keys: Vec<_> = (0..MAX_KEYS + LOOKUP_BATCH)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let last = *keys.last().unwrap();
        let item = candidate(&source, b"payload");
        publish(&mut tier, &source.layout, last, item.clone())?;
        let mut consumers = Consumers::default();
        for &key in &keys {
            consumers.register(key);
            if key != last {
                consumers.finished(key);
            }
        }
        let batch = Lookups {
            store: &store,
            interested: &|_, _| true,
            consumers: &consumers,
            budget: Budget::Fetch {
                until: None,
                users: None,
                cancelled: &OnceLock::new(),
            },
        };
        let mut totals = Totals::default();
        let count = keys.len();
        let schedule = Mutex::new(Schedule::new(keys.into_iter()));
        batch.background(&mut tier, &schedule, count, MAX_READERS, &mut totals);
        assert_eq!(totals.retired, count - 1);
        assert_eq!(totals.index_reads, 1);
        assert_eq!(totals.prefetched, 1);
        assert_eq!(store.current_index(last)?.candidates, [item]);
        Ok(())
    }

    #[test]
    fn concurrent_readers_claim_each_key_once() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut tier = Directory::new(&tmp.path().join("remote"));
        let keys: Vec<_> = (0..33_u32)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let batch = Lookups {
            consumers: &Consumers::default(),
            store: &store,
            interested: &|_, _| true,
            budget: Budget::Fetch {
                until: None,
                users: None,
                cancelled: &OnceLock::new(),
            },
        };
        for readers in [1, MAX_READERS] {
            let mut totals = Totals::default();
            batch.background(
                &mut tier,
                &Mutex::new(Schedule::new(keys.clone().into_iter())),
                keys.len(),
                readers,
                &mut totals,
            );
            assert_eq!(totals.index_reads, keys.len());
            assert_eq!(totals.started, keys.len());
            assert_eq!(totals.empty, keys.len());
            assert_eq!(totals.failed_reads, 0);
            assert_eq!(totals.misses, keys.len());
            assert_eq!(totals.index_writes, 0);
        }
        Ok(())
    }

    #[test]
    fn later_lookups_do_not_block_the_caller() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let source = Store::open(&tmp.path().join("source"))?;
        let store = Arc::new(Store::open(&tmp.path().join("consumer"))?);
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let keys: Vec<_> = (0..=INITIAL_LOOKUPS)
            .map(|n| LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes())))
            .collect();
        let last = keys[INITIAL_LOOKUPS];
        let item = candidate(&source, b"payload");
        publish(&mut remote, &source.layout, last, item)?;
        let worker = Persistence::spawn(store.clone(), path.clone(), Box::new(remote), PREFETCH)?;
        let (resume, hold) = mpsc::channel();
        let (started, waiting) = mpsc::channel();
        let hold = Mutex::new(hold);
        worker.prefetch_matching(&store, keys.into_iter(), 1, move |_, _| {
            started.send(()).unwrap();
            hold.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            true
        });
        waiting.recv_timeout(Duration::from_secs(5))?;
        assert!(worker.reading(last));
        assert!(!worker.reading(LookupKey::from_hash(ContentHash::of_bytes(b"other"))));
        // A blocked read must not delay an unrelated, complete publication.
        let upload = LookupKey::from_hash(ContentHash::of_bytes(b"publish"));
        let item = candidate(&store, b"new contents");
        store.update_index(upload, item.clone())?;
        worker.schedule(upload, &item)?;
        let mut observer = Directory::new(&path);
        let deadline = Instant::now() + Duration::from_secs(5);
        while observer.read(upload)?.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // The final transfer is still in progress. Recovery cancels
        // publication even if that transfer subsequently succeeds.
        worker.cancel_prefetch();
        assert!(!worker.reading(last));
        resume.send(())?;
        drop(worker);
        assert!(store.current_index(last)?.candidates.is_empty());
        Ok(())
    }

    #[test]
    fn replay_checks_destination_and_current_membership() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("home"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&store, b"contents");
        store.update_index(key, item.clone())?;
        let id = remote.repository()?.unwrap();
        let outbox = Outbox::open(&store, &path, id)?;
        let intent = outbox.record(&Intent::new(key, &item)?)?.unwrap();
        // A second process may finish the same work after an interrupted reply.
        for _ in 0..2 {
            assert!(matches!(
                outbox.replay(&mut remote, &store, &intent)?,
                Delivery::Published
            ));
        }
        fs::rename(&path, tmp.path().join("old"))?;
        let replacement = Outbox::open(&store, &path, remote.repository()?.unwrap())?;
        assert_ne!(replacement.dir, outbox.dir);
        assert!(outbox.replay(&mut remote, &store, &intent).is_err());
        assert!(remote.read(key)?.is_none());
        store.edit_index(key, |_| Index::default())?;
        assert!(matches!(
            outbox.replay(&mut remote, &store, &intent)?,
            Delivery::Obsolete
        ));
        Ok(())
    }

    #[test]
    fn a_missing_member_cannot_publish_a_root() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("home"))?;
        let path = tmp.path().join("remote");
        let mut remote = Directory::new(&path);
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"key"));
        let item = candidate(&store, b"contents");
        store.update_index(key, item.clone())?;
        let outbox = Outbox::open(&store, &path, remote.repository()?.unwrap())?;
        let intent = outbox.record(&Intent::new(key, &item)?)?.unwrap();
        fs::remove_file(store.layout.object_path(ContentHash::of_bytes(b"contents")))?;
        assert!(matches!(
            outbox.replay(&mut remote, &store, &intent)?,
            Delivery::Obsolete
        ));
        assert!(remote.read(key)?.is_none());
        Ok(())
    }

    #[test]
    fn parallel_publications_share_one_copy_of_each_member() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let item = candidate(&store, b"contents");
        let uploads = Uploads::default();
        let totals = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for n in 0..MAX_WRITERS {
                let mut remote = Directory::new(&tmp.path().join("remote"));
                let item = item.clone();
                let layout = &store.layout;
                let uploaded = &uploads;
                handles.push(scope.spawn(move || -> CargoResult<Totals> {
                    let mut totals = Totals::default();
                    let mut transfer = Transfer {
                        tier: &mut remote,
                        totals: &mut totals,
                        budget: Budget::Publish(&OnceLock::new()),
                        uploaded,
                        operations: 0,
                    };
                    let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
                    publish(&mut transfer, layout, key, item)?;
                    Ok(totals)
                }));
            }
            let mut total = Totals::default();
            for handle in handles {
                total.combine(handle.join().unwrap()?);
            }
            Ok::<_, anyhow::Error>(total)
        })?;
        assert_eq!(totals.blob_writes, 2);
        assert_eq!(totals.reused_uploads, 2 * (MAX_WRITERS - 1));
        assert_eq!(totals.index_writes, MAX_WRITERS);
        Ok(())
    }

    #[test]
    fn only_acknowledged_blobs_are_reused() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let mut remote = Directory::new(&tmp.path().join("remote"));
        let item = candidate(&store, b"contents");
        let mut totals = Totals::default();
        let mut transfer = Transfer {
            tier: &mut remote,
            totals: &mut totals,
            budget: Budget::Publish(&OnceLock::new()),
            uploaded: &Uploads::default(),
            operations: 0,
        };
        let blob = Blob::Object(ContentHash::of_bytes(b"contents"));
        assert!(transfer.put(blob, &tmp.path().join("missing")).is_err());
        for id in [b"one", b"two"] {
            let key = LookupKey::from_hash(ContentHash::of_bytes(id));
            publish(&mut transfer, &store.layout, key, item.clone())?;
        }
        assert_eq!(totals.blob_writes, 2);
        assert_eq!(totals.reused_uploads, 2);
        assert_eq!(totals.index_writes, 2);
        Ok(())
    }

    #[test]
    fn backlogs_give_new_and_recovered_work_a_turn() {
        let mut ready = Backlog::default();
        ready.fresh.extend(["one".into(), "two".into()]);
        ready.recovered.extend(["old".into(), "older".into()]);
        for name in ["one", "old", "two", "older"] {
            assert_eq!(ready.pop().unwrap(), Path::new(name));
        }
    }

    #[test]
    fn adopt_an_unacknowledged_intent_created_after_open() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let worker = Outbox::open(&store, &path, id)?;
        let peer = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"payload");
        let intent = Intent::new(LookupKey::from_hash(id), &item)?;
        let file = peer.record(&intent)?.unwrap();
        drop(peer);
        assert_eq!(worker.record(&intent)?, Some(file.clone()));
        assert!(worker.record(&intent)?.is_none());
        assert_eq!(worker.pending.load(Ordering::Relaxed), 1);
        worker.acknowledge(&file);
        assert_eq!(worker.pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn acknowledgement_by_a_peer_releases_capacity() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let a = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"payload");
        let intent = Intent::new(LookupKey::from_hash(id), &item)?;
        let file = a.record(&intent)?.unwrap();
        let b = Outbox::open(&store, &path, id)?;
        a.acknowledge(&file);
        b.acknowledge(&b.next().unwrap());
        assert_eq!(b.pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn backlog_outlives_the_notification_channel() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let outbox = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"payload");
        for n in 0..272_u32 {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
            let intent = Intent::new(key, &item)?;
            assert!(outbox.record(&intent)?.is_some());
            assert!(outbox.record(&intent)?.is_none());
        }
        let reopened = Outbox::open(&store, &path, id)?;
        assert_eq!(reopened.pending.load(Ordering::Relaxed), 272);
        assert_eq!(std::iter::from_fn(|| reopened.next()).unique().count(), 272);
        Ok(())
    }

    #[test]
    fn publisher_totals_include_completed_and_deferred_work() {
        let mut totals = Totals::default();
        for _ in 0..MAX_WRITERS {
            totals.combine(Totals {
                uploads: 1,
                index_writes: 2,
                blob_writes: 3,
                retries: 4,
                ..Totals::default()
            });
        }
        assert_eq!(totals.uploads, MAX_WRITERS);
        assert_eq!(totals.index_writes, MAX_WRITERS * 2);
        assert_eq!(totals.blob_writes, MAX_WRITERS * 3);
        assert_eq!(totals.retries, MAX_WRITERS * 4);
    }

    #[test]
    fn recovered_work_refills_a_full_window_after_acknowledgement() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Store::open(&tmp.path().join("local"))?;
        let path = tmp.path().join("tier");
        let id = ContentHash::of_bytes(b"repository");
        let dir = Outbox::open(&store, &path, id)?.dir;
        for n in 0..MAX_PENDING + 3 {
            fs::write(dir.join(format!("{n}.json")), [])?;
        }
        let queue = Outbox::open(&store, &path, id)?;
        assert_eq!(queue.pending.load(Ordering::Relaxed), MAX_PENDING);
        let held = queue.next().unwrap();
        while let Some(path) = queue.next() {
            queue.acknowledge(&path);
        }
        assert_eq!(fs::read_dir(&dir)?.count(), 4);
        queue.acknowledge(&held);
        let mut more = 0;
        while let Some(path) = queue.next() {
            more += 1;
            queue.acknowledge(&path);
        }
        assert_eq!(more, 3);
        assert_eq!(queue.pending.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn two_recovering_workers_publish_only_complete_roots() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("tier");
        let mut target = Directory::new(&path);
        let id = target.repository()?.unwrap();
        let queue = Outbox::open(&store, &path, id)?;
        let mut keys = Vec::new();
        for n in 0..16_u32 {
            let data = n.to_le_bytes();
            let key = LookupKey::from_hash(ContentHash::of_bytes(&data));
            let item = candidate(&store, &data);
            store.update_index(key, item.clone())?;
            queue.record(&Intent::new(key, &item)?)?;
            keys.push(key);
        }
        let start = || {
            Persistence::spawn(
                store.clone(),
                path.clone(),
                Box::new(Directory::new(&path)),
                PREFETCH,
            )
        };
        let first = start()?;
        let second = start()?;
        std::thread::scope(|scope| {
            let peer = scope.spawn(|| first.finish(Duration::from_secs(10)));
            second.finish(Duration::from_secs(10))?;
            peer.join().unwrap()
        })?;
        let consumer = Store::open(&tmp.path().join("consumer"))?;
        for key in keys {
            let restored = fetch(&mut target, &consumer, key, |_, _| true)?;
            assert_eq!(
                restored.index.candidates,
                store.current_index(key)?.candidates
            );
        }
        assert_eq!(fs::read_dir(&queue.dir)?.count(), 0);
        Ok(())
    }

    #[test]
    fn saturated_queue_is_replayed_after_restart() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let store = Arc::new(Store::open(&tmp.path().join("local"))?);
        let path = tmp.path().join("tier");
        let mut tier = Directory::new(&path);
        let id = tier.repository()?.unwrap();
        let outbox = Outbox::open(&store, &path, id)?;
        let item = candidate(&store, b"same");
        // Simulate exit between writing an intent and the worker receiving it.
        let mut keys = Vec::new();
        for n in 0..=CHANNEL {
            let key = LookupKey::from_hash(ContentHash::of_bytes(&n.to_le_bytes()));
            store.update_index(key, item.clone())?;
            outbox.record(&Intent::new(key, &item)?)?.unwrap();
            keys.push(key);
        }
        let worker = Persistence::spawn(
            store.clone(),
            path.clone(),
            Box::new(Directory::new(&path)),
            PREFETCH,
        )?;
        worker.prefetch(&store, std::iter::empty());
        worker.finish(Duration::from_secs(5))?;
        drop(worker);
        for key in keys {
            assert!(tier.read(key)?.is_some());
        }
        assert_eq!(fs::read_dir(&outbox.dir)?.count(), 0);
        Ok(())
    }

    #[test]
    fn repeated_builds_release_store_pins_and_drain_restart_backlogs() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let local = tmp.path().join("local");
        let remote = tmp.path().join("remote");
        let mut directory = Directory::new(&remote);
        let repository = directory.repository()?.unwrap();
        for count in [CHANNEL - 1, CHANNEL, CHANNEL + 1, 1] {
            let store = Arc::new(Store::open(&local)?);
            let outbox = Outbox::open(&store, &remote, repository)?;
            assert_eq!(outbox.pending.load(Ordering::Relaxed), 0);
            let item = candidate(&store, b"same");
            let mut keys = Vec::new();
            for index in 0..count {
                let key = LookupKey::from_hash(ContentHash::of_bytes(&index.to_le_bytes()));
                store.update_index(key, item.clone())?;
                outbox.record(&Intent::new(key, &item)?)?.unwrap();
                keys.push(key);
            }
            let worker = Persistence::spawn(
                store.clone(),
                remote.clone(),
                Box::new(Directory::new(&remote)),
                PREFETCH,
            )?;
            worker.prefetch(&store, keys.iter().copied());
            worker.finish(Duration::from_secs(15))?;
            drop(worker);
            assert_eq!(Arc::strong_count(&store), 1);
            assert_eq!(fs::read_dir(&store.layout.staging)?.count(), 0);
            assert_eq!(fs::read_dir(&outbox.dir)?.count(), 0);
            for key in keys {
                let root = directory.read(key)?.unwrap();
                let index = super::super::decode_index(&root.bytes)?;
                assert_eq!(index.candidates, [item.clone()]);
            }
            drop(store);
            let report = crate::shared_storage::report(&local)?;
            assert_eq!(report.objects, 1);
            assert_eq!(report.manifests, 1);
        }
        Ok(())
    }

    #[test]
    fn gc_reclaims_displaced_intents_after_publication_releases_the_store() -> CargoResult<()> {
        let tmp = tempfile::tempdir()?;
        let local = tmp.path().join("local");
        let path = tmp.path().join("provider");
        let store = Store::open(&local)?;
        let layout = store.layout.clone();
        let key = LookupKey::from_hash(ContentHash::of_bytes(b"input"));
        let outbox = Outbox::open(&store, &path, ContentHash::of_bytes(b"repository"))?;
        let enqueue = |bytes: &[u8]| -> CargoResult<PathBuf> {
            let item = candidate(&store, bytes);
            store.update_index_with_limit(key, item.clone(), 1)?;
            Ok(outbox.record(&Intent::new(key, &item)?)?.unwrap())
        };
        let old = enqueue(b"older")?;
        let current = enqueue(b"newer")?;
        let publisher = store.pin(key.as_hash())?;
        drop(store);
        assert!(crate::shared_storage::report(&local).is_err());
        drop(publisher);
        let _exclusive =
            crate::shared_storage::locking::try_lock_exclusive(&layout.gc_lock)?.unwrap();
        let removed = crate::shared_storage::garbage(&layout, None, None)?;
        assert!(removed.contains(&old));
        assert!(!removed.contains(&current));
        assert!(
            old.exists() && current.exists(),
            "preview must preserve both requests"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "outbox_tests.rs"]
mod outbox_tests;
