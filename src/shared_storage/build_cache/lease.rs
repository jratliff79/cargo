//! Advisory local coordination. A lease can delay a command, but it never
//! authorizes a hit. The worker reconstructs the full request and validates
//! every candidate after admission, even if the lease was uncontended.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cargo_util::paths;

use super::{
    Candidate, ContentHash, InputDigest, KeyHasher, Recipe, RootedPath, env_digest, valid_env_name,
};
use crate::compiler::{BuildRunner, Unit};
use crate::shared_storage::{check_directory, locking, open_regular};

pub(crate) enum Probe {
    Proceed,
    Owner(File),
    Busy(Hint),
}

fn bounded_digest(path: &Path, budget: &mut u64) -> Option<ContentHash> {
    let mut source = open_regular(path).ok()?.take(*budget + 1);
    let mut hash = blake3::Hasher::new();
    *budget = budget.checked_sub(io::copy(&mut source, &mut hash).ok()?)?;
    Some(hash.finalize().into())
}

/// Only hash variables that have appeared in recorded conditions. Never
/// use a value reported by another process as evidence of our own inputs.
fn hash_environment(
    key: &mut KeyHasher,
    candidates: &[Candidate],
    digest: impl Fn(&str) -> Option<ContentHash>,
) {
    let names: BTreeSet<_> = candidates
        .iter()
        .flat_map(|candidate| &candidate.env)
        .map(|env| &env.name)
        .filter(|name| valid_env_name(name))
        .collect();
    for name in names {
        match digest(name) {
            Some(hash) => key.hash_field("env", name.as_bytes(), hash),
            None => key.str_field("absent", name),
        }
    }
}

/// Bound the scheduler's work even on the first build, when no dep-info is
/// available. Discard partial evidence. Never open a path from the index.
fn source_evidence(root: &Path) -> Option<BTreeMap<PathBuf, ContentHash>> {
    const LIMIT: u64 = 256 * 1024;
    let mut bytes = LIMIT;
    let mut entries = 128usize;
    let mut sources = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        check_directory(&dir).ok()?;
        for entry in fs::read_dir(dir).ok()? {
            entries = entries.checked_sub(1)?;
            let entry = entry.ok()?;
            let path = entry.path();
            if entry.file_type().ok()?.is_dir() {
                pending.push(path);
                continue;
            }
            sources.insert(
                path.strip_prefix(root).ok()?.to_owned(),
                bounded_digest(&path, &mut bytes)?,
            );
        }
    }
    tracing::trace!(bytes = LIMIT - bytes, "build cache lease inputs hashed");
    Some(sources)
}

/// Check for plausible local hits before waiting. The full request digest
/// also requires the compiler, dependencies and final command. Leave those
/// to the worker. A false positive here only permits duplicate work.
fn rustc_miss(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<ContentHash> {
    // Coordination probes must not report another compiler eligibility decision.
    let cache = runner.unit_cache.clone()?;
    let recipe = Recipe::from_lookup(runner, unit, cache, super::lookup(runner, unit).ok()?)?;
    let index = recipe.cache.store.current_index(recipe.key).ok()?;
    let sources = source_evidence(&recipe.package)?;
    let mut key = KeyHasher::new("cargo-rustc-lease-v1");
    key.hash_field("unit", b"", recipe.key.as_hash());
    for (path, digest) in &sources {
        key.hash_field("source", path.as_os_str().as_encoded_bytes(), *digest);
    }
    if !index.candidates.is_empty() {
        let cmd = runner
            .compilation
            .rustc_process(
                unit,
                runner.is_primary_package(unit),
                runner.bcx.ws.is_member(&unit.pkg),
            )
            .ok()?;
        for candidate in &index.candidates {
            let matches = candidate.files.iter().all(|file| {
                if matches!(
                    file.path,
                    RootedPath::Ws(_) | RootedPath::BuildScriptOut { .. }
                ) {
                    return recipe.matches_dependency_file(file);
                }
                let (RootedPath::Pkg(path), InputDigest::Blake3(hash)) = (&file.path, &file.digest)
                else {
                    return false;
                };
                paths::bytes2path(path).is_ok_and(|path| {
                    super::verified_input(&recipe.package, &path, &sources) == Some(hash)
                })
            });
            if matches
                && candidate.env.iter().all(|env| {
                    valid_env_name(&env.name) && env.value_hash == env_digest(&cmd, &env.name)
                })
            {
                return None;
            }
        }
        hash_environment(&mut key, &index.candidates, |name| env_digest(&cmd, name));
    }
    Some(key.finish_hash())
}

/// The script command and the effects declared by stdout are only available
/// in the worker. Group trusted scripts by the same package and executable
/// digest that goes into that command, plus known environment reads.
fn script_key(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<ContentHash> {
    // Declared generator inputs can include thousands of files. Keep
    // these scans in the worker, outside the scheduler's critical path.
    let trust = runner.bcx.gctx.cli_unstable().build_cache_script.as_ref()?;
    if !trust.inputs.is_empty() {
        return None;
    }
    let recipe = super::script::Recipe::prepare(runner, unit)?;
    let cache = runner.unit_cache.as_ref()?;
    let index = cache.store.current_index(recipe.lookup_key()).ok()?;
    // Include the executable, which may have debug information. Avoid
    // unbounded reads on the scheduler even for an opted-in package.
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut budget = LIMIT;
    let inputs = recipe.input_digest_with(|path| bounded_digest(path, &mut budget))?;
    tracing::trace!(bytes = LIMIT - budget, "build cache lease inputs hashed");
    let mut key = KeyHasher::new("cargo-script-lease-v1");
    key.hash_field("inputs", b"", inputs);
    hash_environment(&mut key, &index.candidates, |name| {
        runner
            .bcx
            .gctx
            .get_env_os(name)
            .map(|value| ContentHash::of_bytes(value.as_encoded_bytes()))
    });
    Some(key.finish_hash())
}

/// A hint may defer a pending command while a lease is busy. Refresh it
/// periodically so changed inputs can stop waiting for an unrelated owner.
#[derive(Clone, Copy)]
pub(crate) struct Hint {
    key: ContentHash,
    observed: Instant,
}

pub(crate) fn probe(runner: &BuildRunner<'_, '_>, unit: &Unit, hint: Option<Hint>) -> Probe {
    let Some(cache) = &runner.unit_cache else {
        return Probe::Proceed;
    };
    let leases = &cache.store.layout.leases;
    if cfg!(target_os = "solaris") || crate::util::flock::is_on_nfs_mount(leases.parent().unwrap())
    {
        return Probe::Proceed;
    }
    probe_key(leases, hint, Instant::now(), || {
        if unit.mode.is_run_custom_build() {
            script_key(runner, unit)
        } else {
            rustc_miss(runner, unit)
        }
    })
}

fn probe_key(
    leases: &Path,
    hint: Option<Hint>,
    now: Instant,
    observe: impl Fn() -> Option<ContentHash>,
) -> Probe {
    const MAX_AGE: Duration = Duration::from_millis(500);
    let recent = hint.filter(|hint| now.duration_since(hint.observed) < MAX_AGE);
    let hint = if let Some(hint) = recent {
        hint
    } else if let Some(key) = observe() {
        Hint { key, observed: now }
    } else {
        return Probe::Proceed;
    };
    match try_acquire(leases, hint.key) {
        // Recheck both the current index and the inputs before assigning
        // ownership. Changed inputs can proceed without coordinating.
        Ok(Some(_)) if recent.is_some() && observe() != Some(hint.key) => Probe::Proceed,
        Ok(Some(lease)) => Probe::Owner(lease),
        Ok(None) => Probe::Busy(hint),
        Err(err) => {
            tracing::debug!(?err, "skipping build cache lease");
            Probe::Proceed
        }
    }
}

fn try_acquire(leases: &Path, key: ContentHash) -> io::Result<Option<File>> {
    check_directory(leases.parent().unwrap())?;
    let path = key.partitioned_path_with_ext(leases, ".lock");
    for dir in [leases, path.parent().unwrap()] {
        match std::fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => check_directory(dir)?,
            Err(e) => return Err(e),
        }
    }
    locking::try_lock_exclusive(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_evidence_requires_a_complete_bounded_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "mod other;").unwrap();
        let module = root.join("src/other.rs");
        fs::write(&module, "pub const N: u8 = 1;").unwrap();
        let first = source_evidence(root).unwrap();
        fs::write(&module, "pub const N: u8 = 2;").unwrap();
        assert_ne!(first, source_evidence(root).unwrap());
        fs::write(&module, vec![0; 256 * 1024]).unwrap();
        assert!(source_evidence(root).is_none());
    }

    #[cfg(all(unix, not(target_os = "solaris")))]
    #[test]
    fn busy_polling_rechecks_inputs_before_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let leases = &dir.path().join("leases");
        let first = ContentHash::of_bytes(b"first");
        let second = ContentHash::of_bytes(b"second");
        let owner = try_acquire(leases, first).unwrap().unwrap();
        let now = Instant::now();
        let Probe::Busy(hint) = probe_key(leases, None, now, || Some(first)) else {
            panic!("expected contention");
        };
        assert!(matches!(
            probe_key(leases, Some(hint), now, || panic!("unexpected rehash")),
            Probe::Busy(_)
        ));
        let later = now + Duration::from_secs(1);
        assert!(matches!(
            probe_key(leases, Some(hint), later, || Some(second)),
            Probe::Owner(_)
        ));
        drop(owner);
        assert!(matches!(
            probe_key(leases, Some(hint), now, || Some(second)),
            Probe::Proceed
        ));
        assert!(matches!(
            probe_key(leases, Some(hint), now, || Some(first)),
            Probe::Owner(_)
        ));
    }

    #[cfg(all(unix, not(target_os = "solaris")))]
    #[test]
    fn a_reclaimed_lease_uses_the_current_file() {
        let dir = tempfile::tempdir().unwrap();
        let leases = &dir.path().join("leases");
        let key = ContentHash::of_bytes(b"request");
        let path = key.partitioned_path_with_ext(leases, ".lock");
        let owner = try_acquire(leases, key).unwrap().unwrap();
        assert!(try_acquire(leases, key).unwrap().is_none());
        drop(owner);
        let old = File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let new = try_acquire(leases, key).unwrap().unwrap();
        assert!(!locking::is_current(&old, &path).unwrap());
        assert!(locking::is_current(&new, &path).unwrap());
        assert!(try_acquire(leases, key).unwrap().is_none());
    }
}
