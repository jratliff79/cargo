//! Transfer immutable file contents and conditionally replace named roots.
//!
//! A backend sees opaque bytes. Only Cargo can merge candidates, determine
//! which blobs they reference, or decide whether a candidate applies.

mod config;
mod directory;
#[cfg(unix)]
mod ipc;
mod persistence;
pub(super) use persistence::{collect_obsolete_intents, pending_uploads};
#[cfg(unix)]
mod protocol;
pub(crate) use config::{
    Destination, GeneratedPackages, generated_packages, history_project, history_settings,
    host_link_id, publication_wait,
};
pub(crate) use persistence::Persistence;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::ensure;
use cargo_util::paths;
use tempfile::NamedTempFile;

use super::keys::{ContentHash, LookupKey};
use super::layout::SharedStorageLayout;
use super::store::{
    Candidate, Index, MAX_CANDIDATES, MAX_INDEX, MAX_MANIFEST, ManifestFiles, Store,
    decode_manifest,
};
use crate::CargoResult;

/// Keep metadata reads bounded even when the source is malformed.
const MAX_OBJECT: u64 = 2 * 1024 * 1024 * 1024;
const MAX_RETRIES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Blob {
    Object(ContentHash),
    Manifest(ContentHash),
}

impl Blob {
    fn hash(self) -> ContentHash {
        match self {
            Self::Object(hash) | Self::Manifest(hash) => hash,
        }
    }

    fn path(self, layout: &SharedStorageLayout) -> PathBuf {
        match self {
            Self::Object(hash) => layout.object_path(hash),
            Self::Manifest(hash) => layout.manifest_path(hash),
        }
    }

    fn limit(self) -> u64 {
        match self {
            Self::Object(_) => MAX_OBJECT,
            Self::Manifest(_) => MAX_MANIFEST,
        }
    }
}

/// A missing token on a write requires that the root is still absent.
struct Root {
    bytes: Vec<u8>,
    token: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Publication {
    Committed,
    Conflict,
}

#[derive(Debug, PartialEq, Eq)]
enum Fetch {
    Present,
    Missing,
}

/// A worker which has stopped attempting connections is different from a
/// provider that returned a malformed frame or denied one request.
#[derive(Debug, thiserror::Error)]
enum ServiceError {
    #[error("storage connection retry budget exhausted")]
    Exhausted,
    #[error("storage request rejected")]
    Rejected,
}

fn retryable(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::*;
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            ConnectionAborted
                | ConnectionRefused
                | ConnectionReset
                | BrokenPipe
                | UnexpectedEof
                | TimedOut
                | WouldBlock
        )
    })
}

/// A single worker owns the connection. Fetches write only to private files.
trait Tier: Send {
    /// Open an independent connection in the same trust domain. Only
    /// the original worker can start a service.
    fn fork(&self) -> Option<Box<dyn Tier>> {
        None
    }

    /// Stop before doing local work, including checking a cached member
    /// that may require no request to the provider.
    fn check_read(&self) -> CargoResult<()> {
        Ok(())
    }

    /// Stable repository identity. Read-only tiers have no upload destination.
    fn repository(&mut self) -> CargoResult<Option<ContentHash>>;
    fn get(&mut self, blob: Blob, into: &mut File) -> CargoResult<Fetch>;
    fn put(&mut self, blob: Blob, source: &Path) -> CargoResult<()>;
    fn read(&mut self, key: LookupKey) -> CargoResult<Option<Root>>;
    fn replace(
        &mut self,
        key: LookupKey,
        expected: Option<&str>,
        bytes: &[u8],
    ) -> CargoResult<Publication>;
}

fn regular_file(path: &Path, limit: u64) -> CargoResult<File> {
    super::check_partition(path)?;
    let file = super::open_regular(path)?;
    ensure!(file.metadata()?.len() <= limit, "oversized storage entry");
    Ok(file)
}

fn verify(blob: Blob, path: &Path) -> CargoResult<()> {
    let mut hasher = blake3::Hasher::new();
    let file = regular_file(path, blob.limit())?.take(blob.limit() + 1);
    hasher.update_reader(file)?;
    let len = hasher.count();
    ensure!(
        len <= blob.limit() && ContentHash::from_blake3(hasher.finalize()) == blob.hash(),
        "invalid storage object {}",
        blob.hash()
    );
    Ok(())
}

/// The winner of the installation race must satisfy the same checks as
/// a newly fetched file. A directory or a truncated file is never a hit.
fn install(
    blob: Blob,
    dest: &Path,
    write: impl FnOnce(&mut File) -> CargoResult<Fetch>,
) -> CargoResult<Fetch> {
    if dest.try_exists()? {
        verify(blob, dest)?;
        return Ok(Fetch::Present);
    }
    let parent = dest.parent().unwrap();
    paths::create_dir_all(parent)?;
    super::check_partition(dest)?;
    let mut staged = NamedTempFile::new_in(parent)?;
    if write(staged.as_file_mut())? == Fetch::Missing {
        return Ok(Fetch::Missing);
    }
    let staged = staged.into_temp_path();
    verify(blob, &staged)?;
    match staged.persist_noclobber(dest) {
        Ok(()) => {}
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => verify(blob, dest)?,
        Err(err) => return Err(err.error.into()),
    }
    Ok(Fetch::Present)
}

fn members(
    layout: &SharedStorageLayout,
    manifest: ContentHash,
) -> CargoResult<BTreeSet<ContentHash>> {
    let bytes = super::read_limited(&layout.manifest_path(manifest), MAX_MANIFEST)?;
    ensure!(
        ContentHash::of_bytes(&bytes) == manifest,
        "invalid storage manifest {manifest}"
    );
    let manifest: ManifestFiles = decode_manifest(&bytes)?;
    Ok(manifest.files.into_values().map(|file| file.hash).collect())
}

fn present(tier: &mut dyn Tier, local: &SharedStorageLayout, blob: Blob) -> CargoResult<bool> {
    let mut file = NamedTempFile::new_in(&local.staging)?;
    if tier.get(blob, file.as_file_mut())? == Fetch::Missing {
        return Ok(false);
    }
    verify(blob, file.path())?;
    Ok(true)
}

/// Transfer the exact closure for one candidate, never the entire local
/// index. A later update may have added candidates we did not upload.
fn publish(
    tier: &mut dyn Tier,
    local: &SharedStorageLayout,
    key: LookupKey,
    candidate: Candidate,
) -> CargoResult<()> {
    ensure!(
        !candidate.is_unconditional(),
        "cannot export a mutable snapshot"
    );
    let objects = members(local, candidate.entry)?;
    // A source snapshot has one object, keyed by the digest of the
    // captured bytes. A prior acknowledgement alone cannot survive root
    // eviction or loss of an immutable member. Check the live destination
    // before suppressing either write, even on a replay after restart.
    if let Some(hash) = candidate.request
        && objects.len() == 1
        && objects.contains(&hash)
        && candidate.env.is_empty()
        && candidate.files.is_empty()
        && let Some(root) = tier.read(key)?
        && decode_index(&root.bytes)?.candidates.contains(&candidate)
        && present(tier, local, Blob::Manifest(candidate.entry))?
        && present(tier, local, Blob::Object(hash))?
    {
        tracing::trace!(%key, "verified published source snapshot");
        return Ok(());
    }
    for hash in objects {
        let blob = Blob::Object(hash);
        let source = blob.path(local);
        verify(blob, &source)?;
        tier.put(blob, &source)?;
    }
    tier.put(
        Blob::Manifest(candidate.entry),
        &local.manifest_path(candidate.entry),
    )?;
    merge(tier, key, candidate)
}

// Removing competing outputs alone is not idempotent. If the reply to
// that removal is lost, retrying would insert the second output again.
// Commit the evidence in the same conditional write as the removal.
// Ordinary roots keep their v1 encoding. Older clients must reject a
// quarantined root rather than silently dropping its conflict history.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "schema", deny_unknown_fields)]
enum RecoveryIndex {
    #[serde(rename = "cargo.index.quarantine.v1")]
    Quarantined {
        candidates: Vec<Candidate>,
        conflicts: Vec<ContentHash>,
    },
}

// Keep this in sync with Candidate::has_same_conditions. The entry is
// deliberately excluded: neither producer can break the tie on replay.
fn conditions(c: &Candidate) -> CargoResult<ContentHash> {
    Ok(ContentHash::of_bytes(&serde_json::to_vec(&(
        "cargo.conflict.v1",
        &c.request,
        &c.files,
        &c.env,
    ))?))
}

fn decode_root(bytes: &[u8]) -> CargoResult<(Index, Vec<ContentHash>)> {
    ensure!(bytes.len() as u64 <= MAX_INDEX, "oversized storage index");
    if let Ok(index) = super::store::decode_index(bytes) {
        return Ok((index, Vec::new()));
    }
    let RecoveryIndex::Quarantined {
        candidates,
        conflicts,
    } = serde_json::from_slice(bytes)?;
    ensure!(
        (1..=MAX_CANDIDATES).contains(&conflicts.len()),
        "invalid conflict count"
    );
    let index = super::store::checked_index(candidates)?;
    ensure!(
        conflicts.len() < MAX_CANDIDATES || index.candidates.is_empty(),
        "saturated root"
    );
    for c in &index.candidates {
        ensure!(
            !conflicts.contains(&conditions(c)?),
            "quarantined candidate"
        );
    }
    Ok((index, conflicts))
}

fn decode_index(bytes: &[u8]) -> CargoResult<Index> {
    Ok(decode_root(bytes)?.0)
}

fn merge(tier: &mut dyn Tier, key: LookupKey, candidate: Candidate) -> CargoResult<()> {
    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            // Contended filesystem locks can otherwise consume the entire
            // retry budget while the winning writer is still replacing a file.
            std::thread::sleep(std::time::Duration::from_micros(250 << attempt));
        }
        let root = tier.read(key)?;
        let (current, mut conflicts) = match &root {
            Some(root) => decode_root(&root.bytes)?,
            None => Default::default(),
        };
        if current.candidates.contains(&candidate)
            || conflicts.len() == MAX_CANDIDATES
            || (!conflicts.is_empty() && conflicts.contains(&conditions(&candidate)?))
        {
            return Ok(());
        }
        let next = Index {
            candidates: vec![candidate.clone()],
        };
        let merged = current.merge_newer_with_limit(next, MAX_CANDIDATES);
        // A new candidate is first unless an existing output disagreed.
        if merged.candidates.first() != Some(&candidate) {
            conflicts.push(conditions(&candidate)?);
        }
        let bytes = if conflicts.is_empty() {
            serde_json::to_vec(&merged)?
        } else {
            // Never evict evidence to make room for another conflict.
            // Quarantine the whole key until the root is evicted.
            let candidates = if conflicts.len() == MAX_CANDIDATES {
                Vec::new()
            } else {
                merged.candidates
            };
            serde_json::to_vec(&RecoveryIndex::Quarantined {
                candidates,
                conflicts,
            })?
        };
        ensure!(bytes.len() as u64 <= MAX_INDEX, "oversized storage index");
        let expected = root.as_ref().map(|root| root.token.as_str());
        if tier.replace(key, expected, &bytes)? == Publication::Committed {
            return Ok(());
        }
    }
    anyhow::bail!("storage index remains busy")
}

/// Candidates are counted separately from keys. A single root can contain
/// a local match, a stale alternative and a new variant worth importing.
#[derive(Default)]
struct Lookup {
    index: Index,
    filtered: usize,
    local: usize,
    incomplete: usize,
}

/// Make immutable data available first. The caller can then merge the
/// returned candidates under its short local lock without any provider I/O.
fn fetch(
    tier: &mut dyn Tier,
    store: &Store,
    key: LookupKey,
    interested: impl Fn(LookupKey, &Candidate) -> bool,
) -> CargoResult<Lookup> {
    let Some(root) = tier.read(key)? else {
        return Ok(Lookup::default());
    };
    let local = &store.layout;
    let known = store.read_index(key);
    let mut fetched = Lookup::default();
    'candidate: for candidate in decode_index(&root.bytes)?.candidates {
        tier.check_read()?;
        if candidate.is_unconditional() || !interested(key, &candidate) {
            fetched.filtered += 1;
            continue;
        }
        // Checking reachability suffices to skip a redundant transfer. The
        // consumer still verifies the bytes it actually materializes.
        if known.candidates.contains(&candidate)
            && let Ok(files) = members(local, candidate.entry)
            && files.iter().all(|hash| local.object_path(*hash).is_file())
        {
            fetched.local += 1;
            continue;
        }
        let manifest = Blob::Manifest(candidate.entry);
        if install(manifest, &manifest.path(local), |out| {
            tier.get(manifest, out)
        })? == Fetch::Missing
        {
            fetched.incomplete += 1;
            continue;
        }
        for hash in members(local, candidate.entry)? {
            tier.check_read()?;
            let blob = Blob::Object(hash);
            if install(blob, &blob.path(local), |out| tier.get(blob, out))? == Fetch::Missing {
                fetched.incomplete += 1;
                continue 'candidate;
            }
        }
        fetched.index.candidates.push(candidate);
    }
    Ok(fetched)
}
