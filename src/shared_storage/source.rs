//! Invocation-wide source snapshots. Capture bytes under the package-cache
//! lock. Only verified immutable objects and keys survive resolution, so a
//! nested resolution or a build retry cannot queue the same upload twice.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::keys::{ContentHash, LookupKey};
use super::store::{Candidate, LoadedManifest, Store, StoredFile};
use super::tier::Persistence;
use crate::workspace::SourceId;
use crate::{CargoResult, GlobalContext};

/// Reject URL credentials even for hashing. The literal SSH transport
/// account `git` is allowed only for Git dependencies, never for registries.
pub(crate) fn identity(source: &SourceId) -> Option<&str> {
    let url = source.url();
    if url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    match url.username() {
        "" => {}
        "git" if source.is_git() && url.scheme() == "ssh" => {}
        _ => return None,
    }
    if source.is_git() {
        // CanonicalUrl can change schemes, fold case and strip path suffixes.
        // Snapshots must distinguish the actual remotes Cargo fetches from.
        Some(url.as_str())
    } else {
        Some(source.canonical_url().raw_canonicalized_url().as_str())
    }
}

pub(crate) fn key(kind: &str, fields: &[&str]) -> LookupKey {
    let mut h = blake3::Hasher::new_derive_key("cargo.source.v1");
    for field in std::iter::once(kind).chain(fields.iter().copied()) {
        h.update(&(field.len() as u64).to_le_bytes());
        h.update(field.as_bytes());
    }
    LookupKey::from_hash(h.finalize().into())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    source: LookupKey,
    files: BTreeMap<String, StoredFile>,
}

#[derive(Default)]
struct Invocation {
    looked_up: BTreeSet<LookupKey>,
    pending: BTreeMap<LookupKey, Candidate>,
    failures: usize,
}

enum Capture {
    Stored,
    AlreadyPending,
}

pub(crate) struct SourceCache {
    store: Arc<Store>,
    tier: Option<Persistence>,
    state: Mutex<Invocation>,
}

impl SourceCache {
    pub(crate) fn new(gctx: &GlobalContext, store: Arc<Store>) -> CargoResult<Self> {
        let tier = Persistence::start(gctx, store.clone())?;
        Ok(Self {
            store,
            tier,
            state: Mutex::default(),
        })
    }

    /// Read a complete snapshot, bounded by the consumer's format limit.
    /// Missing or untrusted candidates leave ordinary fetching available.
    pub(crate) fn read(&self, key: LookupKey, limit: u64) -> Option<Vec<u8>> {
        let result = self.lookup(key, limit);
        if let Some(sink) = &self.store.observer {
            sink.send(super::analysis::Event::Source {
                bytes: result.as_ref().map(|bytes| bytes.len() as u64),
            });
        }
        result
    }

    fn lookup(&self, key: LookupKey, limit: u64) -> Option<Vec<u8>> {
        if let Some(bytes) = self.read_local(key, limit) {
            return Some(bytes);
        }
        if !self.state.lock().unwrap().looked_up.insert(key) {
            return None;
        }
        self.tier
            .as_ref()?
            .prefetch(&self.store, std::iter::once(key));
        self.read_local(key, limit)
    }

    fn read_local(&self, key: LookupKey, limit: u64) -> Option<Vec<u8>> {
        for candidate in self.store.read_index(key).candidates {
            let LoadedManifest::Found(_pin, manifest) =
                self.store.load_manifest::<Snapshot>(candidate.entry)
            else {
                continue;
            };
            let Some(file) = manifest.files.get("data") else {
                continue;
            };
            if manifest.source != key
                || manifest.files.len() != 1
                || candidate.request != Some(file.hash)
                || !candidate.env.is_empty()
                || !candidate.files.is_empty()
            {
                continue;
            }
            let path = self.store.layout.object_path(file.hash);
            if let Ok(bytes) = super::read_limited(&path, limit)
                && ContentHash::of_bytes(&bytes) == file.hash
            {
                self.store.touch_index(key);
                tracing::debug!(%key, "loaded source snapshot");
                return Some(bytes);
            }
        }
        None
    }

    pub(crate) fn record(&self, key: LookupKey, data: &[u8]) {
        let bytes = match self.capture(key, data) {
            Ok(Capture::AlreadyPending) => return,
            Ok(Capture::Stored) => Some(data.len() as u64),
            Err(error) => {
                self.state.lock().unwrap().failures += 1;
                tracing::debug!(%error,"could not capture source snapshot");
                None
            }
        };
        if let Some(sink) = &self.store.observer {
            sink.send(super::analysis::Event::Capture { bytes });
        }
    }

    fn capture(&self, key: LookupKey, data: &[u8]) -> CargoResult<Capture> {
        let hash = ContentHash::of_bytes(data);
        if self
            .state
            .lock()
            .unwrap()
            .pending
            .get(&key)
            .is_some_and(|c| c.request == Some(hash))
        {
            return Ok(Capture::AlreadyPending);
        }
        let mut staged = tempfile::NamedTempFile::new_in(&self.store.layout.staging)?;
        staged.write_all(data)?;
        let object = self.store.store_object(staged.path(), hash)?;
        let snapshot = Snapshot {
            source: key,
            files: BTreeMap::from([("data".to_owned(), object.file)]),
        };
        let (entry, _pin) = self.store.write_manifest(&snapshot)?;
        // A refreshed index is a distinct immutable snapshot. Unlike compiled
        // outputs, different snapshots of a mutable source can coexist.
        let candidate = Candidate {
            request: Some(hash),
            ..Candidate::unconditional(entry)
        };
        self.state.lock().unwrap().pending.insert(key, candidate);
        Ok(Capture::Stored)
    }

    /// Let the source worker overlap the compiler worker as it drains its
    /// outbox. Resolution can run again, so keep the worker open until exit.
    pub(crate) fn schedule(&self, wait: Duration) {
        self.publish(Some(wait));
    }

    pub(crate) fn finish(&self, wait: Option<Duration>) -> CargoResult<()> {
        let started = Instant::now();
        self.publish(wait);
        if let Some(wait) = wait {
            let tier = self.tier.as_ref().ok_or_else(|| {
                anyhow::anyhow!("storage.build-cache-wait requires an enabled storage destination")
            })?;
            tier.finish(wait.saturating_sub(started.elapsed()))?;
            let state = self.state.lock().unwrap();
            anyhow::ensure!(
                state.failures == 0,
                "failed to publish {} source snapshots locally",
                state.failures
            );
        } else if let Some(tier) = &self.tier {
            tier.finish_best_effort();
        }
        Ok(())
    }

    fn publish(&self, wait: Option<Duration>) {
        let tier = self.tier.as_ref();
        let pending = std::mem::take(&mut self.state.lock().unwrap().pending);
        if pending.is_empty() {
            return;
        }
        if let Some(tier) = tier {
            tier.discover(wait);
        }
        for (key, candidate) in pending {
            if let Err(error) = self
                .store
                .update_index_with_limit(key, candidate.clone(), 4)
            {
                self.state.lock().unwrap().failures += 1;
                tracing::debug!(%error, "could not publish source snapshot");
                continue;
            }
            tracing::debug!(%key, "published source snapshot");
            if let Some(tier) = tier
                && let Err(error) = tier.schedule(key, &candidate)
            {
                tracing::debug!(%error, "could not schedule source upload");
            }
        }
    }
}

impl Drop for SourceCache {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = self.finish(None);
        }
    }
}

impl std::fmt::Debug for SourceCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceCache").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::GitReference;
    use url::Url;

    #[test]
    fn count_each_pending_snapshot_once() {
        let root = tempfile::tempdir().unwrap();
        let cache = SourceCache {
            store: Arc::new(Store::open(root.path()).unwrap()),
            tier: None,
            state: Mutex::default(),
        };
        let key = key("test", &["one"]);
        assert!(matches!(cache.capture(key, b"a"), Ok(Capture::Stored)));
        assert!(matches!(
            cache.capture(key, b"a"),
            Ok(Capture::AlreadyPending)
        ));
        assert!(matches!(cache.capture(key, b"b"), Ok(Capture::Stored)));
    }

    fn git_source(url: &str) -> SourceId {
        SourceId::for_git(&Url::parse(url).unwrap(), GitReference::DefaultBranch).unwrap()
    }

    #[test]
    fn git_snapshot_identity_preserves_transport_and_path() {
        let repo = git_source("ssh://git@example.org/Org/Repo.git");
        // Give the alias a distinct reference so SourceId interning keeps
        // both transport URLs alive in this process.
        let alias = SourceId::for_git(
            &Url::parse("ssh://git@example.org/Org/Repo").unwrap(),
            GitReference::Branch("main".to_owned()),
        )
        .unwrap();
        assert_eq!(repo.canonical_url(), alias.canonical_url());
        assert_ne!(identity(&repo), identity(&alias));

        for remote in [
            "ssh://git@example.org/Org/Repo.git",
            "ssh://example.org/Org/Repo.git",
            "ssh://git@example.org:2222/Org/Repo.git",
            "ssh://git@mirror.example.org/Org/Repo.git",
            "ssh://git@example.org/org/repo.git",
            "https://example.org/Org/Repo.git",
        ] {
            assert_eq!(identity(&git_source(remote)), Some(remote));
        }
    }

    #[test]
    fn git_snapshot_rejects_private_urls() {
        for remote in [
            "https://git@example.org/repo",
            "https://token@example.org/repo",
            "ssh://token@example.org/repo",
            "ssh://g%69t@example.org/repo",
            "ssh://git:password@example.org/repo",
            "ssh://git@example.org/repo?token",
            "ssh://git@example.org/repo#token",
        ] {
            let registry = SourceId::for_registry(&Url::parse(remote).unwrap()).unwrap();
            assert!(identity(&registry).is_none());
            assert!(identity(&git_source(remote)).is_none());
        }
        let ssh = Url::parse("ssh://git@example.org/repo").unwrap();
        assert!(identity(&SourceId::for_registry(&ssh).unwrap()).is_none());
    }
}
