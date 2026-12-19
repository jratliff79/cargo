//! Fingerprint finished producer outputs, never provisional metadata.
//! Include indirect libraries that rustc can find on its dependency search path.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex, OnceLock};

use cargo_util_schemas::core::CrateType;

use super::{
    BuildRunner, ContentHash, KeyHasher, Unit, UnitCache, UnitIndex, file_digest, snapshot,
};

pub(super) fn producers<'a>(runner: &'a BuildRunner<'_, '_>, unit: &Unit) -> Option<Vec<&'a Unit>> {
    let mut seen = BTreeSet::new();
    let mut pending = Vec::from([unit]);
    let mut producers = Vec::new();
    while let Some(parent) = pending.pop() {
        for edge in runner.unit_deps(parent) {
            let dep = &edge.unit;
            if dep.mode.is_run_custom_build() {
                if parent != unit || dep.pkg.package_id() != unit.pkg.package_id() {
                    return None;
                }
                producers.push(dep);
                continue;
            }
            if !seen.insert(runner.bcx.unit_to_index[dep]) {
                continue;
            }
            if dep.artifact.is_true()
                || !dep.target.is_lib()
                || dep.is_std
                || !matches!(
                    dep.target.rustc_crate_types().as_slice(),
                    [CrateType::Lib | CrateType::Rlib]
                )
            {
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
    artifacts: BTreeMap<PathBuf, PathBuf>,
    generated: Option<Generated>,
}

struct Generated {
    stdout: PathBuf,
    out_dir: PathBuf,
}

impl Inputs {
    pub(super) fn prepare(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let mut inputs = Self::default();
        for dep in producers(runner, unit)? {
            inputs.producers.insert(runner.bcx.unit_to_index[dep]);
            if dep.mode.is_run_custom_build() {
                if inputs.generated.is_some() {
                    return None;
                }
                inputs.generated = Some(Generated {
                    stdout: runner.files().build_script_run_dir(dep).join("stdout"),
                    out_dir: runner.files().out_dir(dep),
                });
            } else {
                for output in &*runner.outputs(dep).ok()? {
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
        if self.generated.is_some() {
            return None;
        }
        let mut hash = KeyHasher::new("rustc-metadata-v1");
        let mut count = 0;
        for (path, relative) in &self.artifacts {
            if path.extension()? == "rmeta" {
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

    pub(super) fn digest(&self, cache: &UnitCache) -> Option<ContentHash> {
        if !self.complete(cache) {
            return None;
        }
        let mut hash = KeyHasher::new("library-dependencies-v1");
        for (path, relative) in &self.artifacts {
            hash.hash_field(
                "artifact",
                relative.as_os_str().as_encoded_bytes(),
                cache.artifacts.digest(path)?,
            );
        }
        if let Some(generated) = &self.generated {
            hash.hash_field("directives", b"", file_digest(&generated.stdout)?);
            for (path, digest) in snapshot(&generated.out_dir, |_| true)? {
                hash.hash_field("generated", path.as_os_str().as_encoded_bytes(), digest);
            }
        }
        Some(hash.finish_hash())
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
    fn digest(&self, path: &Path) -> Option<ContentHash> {
        file_digest(path)
    }

    #[cfg(target_os = "linux")]
    fn digest(&self, path: &Path) -> Option<ContentHash> {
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
            let digest = file_digest(path)?;
            (identity(path)? == before).then_some(digest)
        })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn shared_digest_requires_unchanged_identity_and_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dependency.rlib");
        fs::write(&path, "original").unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let artifacts = Artifacts::default();
        let first = artifacts.digest(&path).unwrap();
        assert_eq!(artifacts.digest(&path), Some(first));
        fs::write(&path, "replaced").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let edited = artifacts.digest(&path).unwrap();
        assert_ne!(edited, first);
        assert_eq!(Some(edited), file_digest(&path));
        let next = temp.path().join("next.rlib");
        fs::write(&next, "from-new").unwrap();
        fs::rename(next, &path).unwrap();
        assert_ne!(artifacts.digest(&path).unwrap(), edited);
        artifacts.clear();
        assert!(artifacts.files.lock().unwrap().is_empty());
        fs::remove_file(&path).unwrap();
        assert!(artifacts.digest(&path).is_none());
    }
}
