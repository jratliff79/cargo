//! Fingerprint finished producer outputs, never provisional metadata.
//! Limit the closure to direct leaf libraries and the package's own script.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use cargo_util_schemas::core::CrateType;

use super::{
    BuildRunner, ContentHash, KeyHasher, Unit, UnitCache, UnitIndex, file_digest, snapshot,
};

pub(super) fn supported(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    runner.unit_deps(unit).iter().all(|dep| {
        let dep = &dep.unit;
        if dep.mode.is_run_custom_build() {
            return dep.pkg.package_id() == unit.pkg.package_id();
        }
        runner.unit_deps(dep).is_empty()
            && !dep.artifact.is_true()
            && dep.target.is_lib()
            && !dep.is_std
            && matches!(
                dep.target.rustc_crate_types().as_slice(),
                [CrateType::Lib | CrateType::Rlib]
            )
    })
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
        for dep in runner.unit_deps(unit) {
            let dep = &dep.unit;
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

    pub(super) fn digest(&self, cache: &UnitCache) -> Option<ContentHash> {
        if !self.is_empty() && !self.producers.is_subset(&cache.completed.lock().unwrap()) {
            return None;
        }
        let mut hash = KeyHasher::new("library-dependencies-v1");
        for (path, relative) in &self.artifacts {
            hash.hash_field(
                "artifact",
                relative.as_os_str().as_encoded_bytes(),
                file_digest(path)?,
            );
        }
        if let Some(generated) = &self.generated {
            hash.hash_field("directives", b"", file_digest(&generated.stdout)?);
            for (path, digest) in snapshot(&generated.out_dir)? {
                hash.hash_field("generated", path.as_os_str().as_encoded_bytes(), digest);
            }
        }
        Some(hash.finish_hash())
    }
}
