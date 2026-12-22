//! Fingerprint exactly the products visible to this invocation.
//! Include indirect libraries that rustc can find on its dependency search path.

use crate::compiler::{BuildScriptOutputs, CompileKind, UnitHash};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

use cargo_util::ProcessBuilder;
use cargo_util_schemas::core::CrateType;

use super::macros::Macros;
use super::native;
use super::{
    BuildRunner, CompileMode, ContentHash, KeyHasher, Product, Unit, UnitCache, UnitIndex,
    file_digest, snapshot,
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
                // Expansion loads the finished host library. Publication
                // depends on what the library does in the compiler, which
                // can only be observed on this host.
                if dep.mode != CompileMode::Build
                    || !dep.kind.is_host()
                    || runner.bcx.rustc().host.as_str() != "x86_64-unknown-linux-gnu"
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Consumption {
    Metadata,
    Objects,
}

pub(super) struct Inputs {
    consumption: Consumption,
    // A link or macro expansion cannot run against provisional evidence.
    required: BTreeSet<UnitIndex>,
    pub(super) producers: BTreeSet<UnitIndex>,
    macros: Macros,
    /// Package roots whose contents a registry or Git revision pins.
    immutable_sources: BTreeSet<PathBuf>,
    /// Package roots of libraries that can change between builds.
    mutable_sources: BTreeSet<PathBuf>,
    /// Output directories of the build scripts of other packages, which only
    /// matter if the compiler reads one of their files.
    script_outputs: BTreeSet<PathBuf>,
    artifacts: BTreeMap<PathBuf, PathBuf>,
    generated: BTreeMap<PathBuf, Generated>,
    /// Known only after the build scripts of dependencies have run.
    pub(super) native: native::Directories,
}

pub(super) struct Snapshot {
    pub(super) digest: ContentHash,
    /// Only files observed in completed script output trees. Paths are
    /// relative to the build directory, just like the artifact keys.
    pub(super) generated: BTreeMap<PathBuf, ContentHash>,
}

struct Generated {
    outputs: Arc<Mutex<BuildScriptOutputs>>,
    unit: UnitHash,
    stdout: PathBuf,
    out_dir: PathBuf,
}

impl Generated {
    // A script can inject native dependencies even without a manifest
    // links declaration. Neither the archive nor the linker script would
    // necessarily appear in the compiler's dep-info.
    fn directives(&self) -> Option<ContentHash> {
        // Consult Cargo's effective parsed effects, including overrides.
        // A links namespace by itself says nothing about native inputs.
        {
            let outputs = self.outputs.lock().unwrap();
            let output = outputs.get(self.unit)?;
            if !output.library_paths.is_empty()
                || !output.library_links.is_empty()
                || !output.linker_args.is_empty()
            {
                return None;
            }
        }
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
    fn empty(consumption: Consumption) -> Self {
        Self {
            consumption,
            required: BTreeSet::new(),
            producers: BTreeSet::new(),
            macros: Macros::default(),
            immutable_sources: BTreeSet::new(),
            mutable_sources: BTreeSet::new(),
            script_outputs: BTreeSet::new(),
            artifacts: BTreeMap::new(),
            generated: BTreeMap::new(),
            native: native::Directories::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(producers: impl IntoIterator<Item = UnitIndex>) -> Self {
        let mut inputs = Self::empty(Consumption::Metadata);
        inputs.producers.extend(producers);
        inputs
    }

    pub(super) fn prepare(
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        product: Product,
    ) -> Option<Self> {
        let deps = producers(runner, unit)?;
        let consumption = if cfg!(unix)
            && !product.links_host_tool()
            && deps.iter().all(|dep| {
                dep.mode.is_run_custom_build()
                    || dep.target.proc_macro()
                    || runner.uses_metadata(unit, dep)
            }) {
            Consumption::Metadata
        } else {
            Consumption::Objects
        };
        let mut inputs = Self::empty(consumption);
        let host = runner.bcx.target_data.info(CompileKind::Host);
        inputs.macros = Macros::new(host.sysroot_target_libdir.clone());
        for dep in deps {
            // An rmeta doesn't name the private script files of its package,
            // except the source of a declared macro. The consumer's own script
            // and its actual compiler arguments are always checked. Real links
            // retain the complete closure.
            if consumption == Consumption::Metadata
                && dep.mode.is_run_custom_build()
                && dep.pkg != unit.pkg
            {
                inputs.script_outputs.insert(runner.files().out_dir(dep));
                continue;
            }
            let source = dep.pkg.package_id().source_id();
            if source.is_registry() || source.is_git() {
                inputs.immutable_sources.insert(dep.pkg.root().to_owned());
            } else if dep.mode == CompileMode::Build || dep.mode.is_check() {
                inputs.mutable_sources.insert(dep.pkg.root().to_owned());
            }
            let index = runner.bcx.unit_to_index[dep];
            inputs.producers.insert(index);
            if consumption == Consumption::Objects
                || dep.target.proc_macro()
                || dep.mode.is_run_custom_build()
            {
                inputs.required.insert(index);
            }
            if dep.mode.is_run_custom_build() {
                let out_dir = runner.files().out_dir(dep);
                let relative = out_dir
                    .strip_prefix(runner.bcx.ws.build_dir().as_path_unlocked())
                    .ok()?
                    .to_owned();
                // Overrides have no executable edge and no authoritative
                // local stdout. Never accept a stale run in their place.
                if runner.unit_deps(dep).is_empty() {
                    return None;
                }
                let generated = Generated {
                    outputs: runner.build_script_outputs.clone(),
                    unit: runner.get_run_build_script_metadata(dep),
                    stdout: runner.files().build_script_run_dir(dep).join("stdout"),
                    out_dir,
                };
                if inputs.generated.insert(relative, generated).is_some() {
                    return None;
                }
            } else if dep.target.proc_macro() {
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
                inputs.macros.insert(dep.pkg.package_id(), path.clone());
                inputs.artifacts.insert(path.clone(), relative.to_owned());
            } else {
                let outputs = runner.outputs(dep).ok()?;
                if consumption == Consumption::Metadata
                    && !outputs
                        .iter()
                        .any(|file| file.flavor == crate::compiler::FileFlavor::Rmeta)
                {
                    return None;
                }
                for output in &*outputs {
                    if output.flavor == crate::compiler::FileFlavor::Unremap
                        || (consumption == Consumption::Metadata
                            && output.flavor != crate::compiler::FileFlavor::Rmeta)
                    {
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

    pub(super) fn macros(&self) -> &Macros {
        &self.macros
    }

    pub(super) fn artifacts(&self) -> impl Iterator<Item = &Path> {
        self.artifacts.keys().map(PathBuf::as_path)
    }

    pub(super) fn immutable_sources(&self) -> impl Iterator<Item = &Path> {
        self.immutable_sources.iter().map(PathBuf::as_path)
    }

    pub(super) fn mutable_sources(&self) -> impl Iterator<Item = &Path> {
        self.mutable_sources.iter().map(PathBuf::as_path)
    }

    /// The order is the same in each worktree.
    pub(super) fn script_outputs(&self) -> impl Iterator<Item = &Path> {
        self.script_outputs.iter().map(PathBuf::as_path)
    }

    /// Complete output trees of build scripts, which the snapshot covers.
    pub(super) fn generated_trees(&self) -> impl Iterator<Item = &Path> {
        (self.generated.values()).map(|generated| generated.out_dir.as_path())
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.artifacts.contains_key(path)
    }

    /// Direct externs have already been checked against the artifact map.
    /// Give each indirect search path a private view in the same order,
    /// including empty directories. No stale archive or shadow crate from
    /// the producer directory can affect a metadata-only request.
    pub(super) fn project(
        &self,
        cmd: &ProcessBuilder,
        build: &Path,
    ) -> std::io::Result<Option<Projection>> {
        if self.consumption == Consumption::Objects || !cmd.get_args().any(|arg| arg == "-L") {
            return Ok(None);
        }
        #[cfg(not(unix))]
        {
            let _ = build;
            unreachable!("metadata projections require Unix");
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir_in(build)?;
            let mut args: Vec<_> = cmd.get_args().cloned().collect();
            for index in 1..args.len() {
                if args[index - 1] != "-L" {
                    continue;
                }
                let path = args[index].to_str().unwrap_or_default();
                if path.starts_with("native=") {
                    continue;
                }
                let Some(source) = path.strip_prefix("dependency=") else {
                    return Err(std::io::ErrorKind::InvalidInput.into());
                };
                let view = dir.path().join(index.to_string());
                std::fs::create_dir(&view)?;
                let source = Path::new(source);
                for path in self
                    .artifacts
                    .keys()
                    .filter(|path| path.parent() == Some(source))
                {
                    std::os::unix::fs::symlink(path, view.join(path.file_name().unwrap()))?;
                }
                args[index] = "dependency=".into();
                args[index].push(view);
            }
            let mut command = cmd.clone();
            command.args_replace(&args);
            Ok(Some(Projection { command, dir }))
        }
    }

    pub(super) fn snapshot(&self, cache: &UnitCache) -> Option<Snapshot> {
        if !self
            .required
            .is_subset(&cache.pipeline.lock().unwrap().completed)
        {
            return None;
        }
        let mut hash = KeyHasher::new(match self.consumption {
            Consumption::Metadata => "rustc-metadata-dependencies-v2",
            Consumption::Objects => "library-dependencies-v1",
        });
        if !self.macros.is_empty() {
            // Older clients also published results they had not reviewed.
            hash.str_field("macro-inputs", "reviewed");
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
        self.native.hash_contents(&mut hash)?;
        Some(Snapshot {
            digest: hash.finish_hash(),
            generated: files,
        })
    }
}

pub(crate) struct Projection {
    pub(crate) command: ProcessBuilder,
    dir: tempfile::TempDir,
}

impl Projection {
    pub(crate) fn directory(&self) -> &Path {
        self.dir.path()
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
    fn search_projection_exposes_only_selected_artifacts_in_order() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("producer");
        fs::create_dir(&source).unwrap();
        let metadata = source.join("libdep.rmeta");
        fs::write(&metadata, "expected").unwrap();
        fs::write(source.join("libdep.rlib"), "archive").unwrap();
        fs::write(source.join("libshadow.rmeta"), "shadow").unwrap();
        let inputs = Inputs {
            consumption: Consumption::Metadata,
            required: BTreeSet::new(),
            producers: BTreeSet::new(),
            macros: Macros::default(),
            immutable_sources: BTreeSet::new(),
            mutable_sources: BTreeSet::new(),
            script_outputs: BTreeSet::new(),
            generated: BTreeMap::new(),
            native: native::Directories::default(),
            artifacts: BTreeMap::from([(metadata, PathBuf::from("producer/libdep.rmeta"))]),
        };
        let mut cmd = ProcessBuilder::new("rustc");
        cmd.arg("-L")
            .arg(format!("dependency={}", source.display()))
            .arg("-L")
            .arg(format!("dependency={}", root.path().display()));
        let view = inputs.project(&cmd, root.path()).unwrap().unwrap();
        let paths: Vec<_> = view
            .command
            .get_args()
            .filter_map(|arg| arg.to_str()?.strip_prefix("dependency=").map(PathBuf::from))
            .collect();
        assert_eq!(paths.len(), 2);
        assert_eq!(
            fs::read_to_string(paths[0].join("libdep.rmeta")).unwrap(),
            "expected"
        );
        assert_eq!(fs::read_dir(&paths[0]).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&paths[1]).unwrap().count(), 0);
        drop(view);
        assert!(!paths[0].exists());
        assert!(source.join("libdep.rlib").exists());
    }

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
