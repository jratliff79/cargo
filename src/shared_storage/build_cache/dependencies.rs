//! Fingerprint finished producer outputs, never provisional metadata.
//! Include indirect libraries that rustc can find on its dependency search path.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex, OnceLock};

use cargo_util_schemas::core::CrateType;

use super::{
    BuildRunner, CompileMode, ContentHash, KeyHasher, Unit, UnitCache, UnitIndex, file_digest,
    snapshot,
};

pub(super) fn producers<'a>(runner: &'a BuildRunner<'_, '_>, unit: &Unit) -> Option<Vec<&'a Unit>> {
    let mut seen = BTreeSet::new();
    let mut pending = Vec::from([unit]);
    let mut producers = Vec::new();
    while let Some(parent) = pending.pop() {
        for edge in runner.unit_deps(parent) {
            let dep = &edge.unit;
            if dep.mode.is_run_custom_build() && dep.pkg.package_id() != parent.pkg.package_id() {
                return None;
            }
            if !seen.insert(runner.bcx.unit_to_index[dep]) {
                continue;
            }
            if dep.mode.is_run_custom_build() {
                // The script has already executed. Its executable and build
                // dependencies are not linked into the consuming product.
                producers.push(dep);
                continue;
            }
            if dep.artifact.is_true() || dep.is_std || !dep.target.is_lib() {
                return None;
            }
            if dep.target.proc_macro() {
                // Expansion loads the finished host library. Its link inputs
                // aren't read by rustc, but its runtime inputs may be opaque.
                if dep.mode != CompileMode::Build
                    || !dep.kind.is_host()
                    || runner.bcx.rustc().host.as_str() != "x86_64-unknown-linux-gnu"
                    || runner.unit_cache.as_ref()?.macro_id.is_none()
                {
                    return None;
                }
                producers.push(dep);
                continue;
            }
            if !matches!(
                dep.target.rustc_crate_types().as_slice(),
                [CrateType::Lib | CrateType::Rlib]
            ) {
                return None;
            }
            pending.push(dep);
            producers.push(dep);
        }
    }
    Some(producers)
}

#[derive(Default)]
pub(super) struct Inputs {
    producers: BTreeSet<UnitIndex>,
    macro_identity: Option<ContentHash>,
    artifacts: BTreeMap<PathBuf, PathBuf>,
    generated: BTreeMap<PathBuf, Generated>,
}

pub(super) struct Snapshot {
    pub(super) digest: ContentHash,
    /// Only files observed in completed script output trees. Paths are
    /// relative to the build directory, just like the artifact keys.
    pub(super) generated: BTreeMap<PathBuf, ContentHash>,
}

struct Generated {
    stdout: PathBuf,
    out_dir: PathBuf,
}

impl Generated {
    // A script can inject native dependencies even without a manifest
    // links declaration. Neither the archive nor the linker script would
    // necessarily appear in the compiler's dep-info.
    fn directives(&self) -> Option<ContentHash> {
        let stdout = std::fs::read_to_string(&self.stdout).ok()?;
        let mut hash = blake3::Hasher::new();
        for line in stdout.split_inclusive('\n') {
            if let Some(key) = line.trim_start().strip_prefix("cargo:") {
                let key = key.strip_prefix(':').unwrap_or(key);
                // Watch paths often contain absolute package paths. They
                // govern script freshness, not the inputs passed to rustc.
                if key.starts_with("rerun-if-changed=") {
                    continue;
                }
                if key.starts_with("rustc-link")
                    || key.starts_with("rustc-flags")
                    || key.starts_with("rustc-cdylib-link-arg")
                {
                    return None;
                }
            }
            hash.update(line.as_bytes());
        }
        Some(hash.finalize().into())
    }
}

impl Inputs {
    pub(super) fn prepare(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let mut inputs = Self::default();
        for dep in producers(runner, unit)? {
            inputs.producers.insert(runner.bcx.unit_to_index[dep]);
            if dep.mode.is_run_custom_build() {
                let out_dir = runner.files().out_dir(dep);
                let relative = out_dir
                    .strip_prefix(runner.bcx.ws.build_dir().as_path_unlocked())
                    .ok()?
                    .to_owned();
                let generated = Generated {
                    stdout: runner.files().build_script_run_dir(dep).join("stdout"),
                    out_dir,
                };
                if inputs.generated.insert(relative, generated).is_some() {
                    return None;
                }
            } else if dep.target.proc_macro() {
                let id = runner.unit_cache.as_ref()?.macro_id.as_deref()?;
                inputs.macro_identity = Some(ContentHash::of_bytes(id.as_bytes()));
                let outputs = runner.outputs(dep).ok()?;
                let mut libraries = outputs.iter().filter(|output| {
                    !matches!(
                        output.flavor,
                        crate::compiler::FileFlavor::DebugInfo
                            | crate::compiler::FileFlavor::Unremap
                    )
                });
                let path = &libraries.next()?.path;
                if path.extension()? != "so" || libraries.next().is_some() {
                    return None;
                }
                let relative = path
                    .strip_prefix(runner.bcx.ws.build_dir().as_path_unlocked())
                    .ok()?;
                inputs.artifacts.insert(path.clone(), relative.to_owned());
            } else {
                for output in &*runner.outputs(dep).ok()? {
                    if output.flavor == crate::compiler::FileFlavor::Unremap {
                        continue;
                    }
                    let path = &output.path;
                    if !matches!(path.extension()?.to_str()?, "rmeta" | "rlib") {
                        return None;
                    }
                    let relative = path
                        .strip_prefix(runner.bcx.ws.build_dir().as_path_unlocked())
                        .ok()?;
                    inputs.artifacts.insert(path.clone(), relative.to_owned());
                }
            }
        }
        Some(inputs)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.producers.is_empty()
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.artifacts.contains_key(path)
    }

    pub(super) fn complete(&self, cache: &UnitCache) -> bool {
        self.is_empty() || self.producers.is_subset(&cache.completed.lock().unwrap())
    }

    // An rlib consumer can start with only metadata. Capture exactly those
    // files so that recording can verify them again after the producers finish.
    pub(super) fn metadata(&self) -> Option<ContentHash> {
        if !self.generated.is_empty() {
            return None;
        }
        let mut hash = KeyHasher::new("rustc-metadata-v1");
        let mut count = 0;
        for (path, relative) in &self.artifacts {
            if matches!(path.extension()?.to_str()?, "rmeta" | "so") {
                hash.hash_field(
                    "metadata",
                    relative.as_os_str().as_encoded_bytes(),
                    file_digest(path)?,
                );
                count += 1;
            }
        }
        (count == self.producers.len()).then(|| hash.finish_hash())
    }

    pub(super) fn snapshot(&self, cache: &UnitCache) -> Option<Snapshot> {
        if !self.complete(cache) {
            return None;
        }
        let mut hash = KeyHasher::new("library-dependencies-v1");
        if let Some(identity) = self.macro_identity {
            hash.hash_field("macro-environment", b"", identity);
        }
        for (path, relative) in &self.artifacts {
            hash.hash_field(
                "artifact",
                relative.as_os_str().as_encoded_bytes(),
                cache.artifacts.digest(path, &cache.store.layout.root)?,
            );
        }
        let mut files = BTreeMap::new();
        for (relative, generated) in &self.generated {
            // Frame each output tree, including empty ones, by producer.
            hash.field("out-dir", relative.as_os_str().as_encoded_bytes());
            hash.hash_field("directives", b"", generated.directives()?);
            for (path, digest) in snapshot(&generated.out_dir, |_| true)? {
                hash.hash_field("generated", path.as_os_str().as_encoded_bytes(), digest);
                files.insert(relative.join(path), digest);
            }
        }
        Some(Snapshot {
            digest: hash.finish_hash(),
            generated: files,
        })
    }
}

/// Share the first verified read across consumers while the scheduler
/// protects the finished producer. An attempt restart ends that protection.
#[derive(Default)]
pub(super) struct Artifacts {
    #[cfg(target_os = "linux")]
    files: Mutex<BTreeMap<ContentHash, Arc<Artifact>>>,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct Artifact {
    digest: OnceLock<Option<ContentHash>>,
}

impl Artifacts {
    pub(super) fn clear(&self) {
        #[cfg(target_os = "linux")]
        self.files.lock().unwrap().clear();
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn digest(&self, path: &Path, _storage: &Path) -> Option<ContentHash> {
        file_digest(path)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn digest(&self, path: &Path, storage: &Path) -> Option<ContentHash> {
        use super::file_identity::identity;

        let Some(before) = identity(path) else {
            return file_digest(path);
        };
        // Do not hold the map lock while hashing unrelated artifacts.
        let entry = self
            .files
            .lock()
            .unwrap()
            .entry(before)
            .or_default()
            .clone();
        *entry.digest.get_or_init(|| {
            let file = std::fs::File::open(path).ok()?;
            let memo = if super::file_identity::local_identity(path, &file) == Some(before) {
                // Direct-mapped, at most 4096 records. The full identity
                // checks the selected slot even after a collision.
                super::memo::Memo::open(
                    storage.join(".artifacts"),
                    &before.to_hex().as_str()[..3],
                    before,
                )
            } else {
                None
            };
            if let Some(hit) = memo.as_ref().and_then(super::memo::Memo::read) {
                tracing::trace!("reused dependency artifact digest");
                return (identity(path)? == before).then_some(hit);
            }
            let digest = super::digest_with_buffer(file, &mut [0; 64 * 1024])?;
            if let Some(memo) = memo
                && identity(path)? == before
            {
                let _ = memo.write(digest);
            }
            (identity(path)? == before).then_some(digest)
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn retained_digest_checks_identity_and_checksum() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependency.rlib");
        fs::write(&path, vec![1; 128 * 1024]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let digest = || Artifacts::default().digest(&path, temp.path()).unwrap();
        let first = digest();
        assert_eq!(first, digest());
        if let Ok(records) = fs::read_dir(temp.path().join(".artifacts")) {
            for record in records {
                fs::write(record.unwrap().path(), [b'0'; 128]).unwrap();
            }
            assert_eq!(first, digest());
        }
        fs::write(&path, vec![2; 128 * 1024]).unwrap();
        assert_ne!(first, digest());
        assert_eq!(Some(digest()), file_digest(&path));
    }

    #[test]
    fn shared_digest_requires_unchanged_identity_and_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependency.rlib");
        fs::write(&path, "original").unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let artifacts = Artifacts::default();
        let first = artifacts.digest(&path, temp.path()).unwrap();
        assert_eq!(artifacts.digest(&path, temp.path()), Some(first));
        fs::write(&path, "replaced").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let edited = artifacts.digest(&path, temp.path()).unwrap();
        assert_ne!(edited, first);
        assert_eq!(Some(edited), file_digest(&path));
        let next = temp.path().join("next.rlib");
        fs::write(&next, "from-new").unwrap();
        fs::rename(next, &path).unwrap();
        assert_ne!(artifacts.digest(&path, temp.path()).unwrap(), edited);
        artifacts.clear();
        assert!(artifacts.files.lock().unwrap().is_empty());
        fs::remove_file(&path).unwrap();
        assert!(artifacts.digest(&path, temp.path()).is_none());
    }
}
