//! Evidence for explicitly trusted, deterministic workspace build scripts.
//!
//! This is not a sandbox. A package name on the command line is the user's
//! assertion that the script obeys the input and effect contract. In particular,
//! rerun directives alone cannot rule out network access or other side effects.

mod generator;
mod inputs;
mod stage;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cargo_util::{ProcessBuilder, paths};
use serde::{Deserialize, Serialize};

use super::{
    BuildRunner, Candidate, CandidateEnv, ContentHash, KeyHasher, LookupKey, Publication,
    StoredFile, Unit, UnitCache, UnitIndex, digest_with_buffer, env_digest, file_digest, sharing,
    valid_env_name,
};
use crate::CargoResult;
use crate::compiler::BuildOutput;
use crate::workspace::BuildCacheSharing;

enum Generator {
    Executable(PathBuf),
    Pinned(generator::Dependencies),
    Closed(generator::Dependencies),
}

pub(crate) struct Planned {
    pub(crate) entry: ContentHash,
    pub(crate) dep_info: Vec<PathBuf>,
    pub(crate) reports: Vec<(UnitIndex, Vec<String>)>,
}

pub(crate) struct Recipe {
    cache: Arc<UnitCache>,
    key: LookupKey,
    generator: Generator,
    package: PathBuf,
    inputs: Vec<PathBuf>,
    workspace: PathBuf,
    home: PathBuf,
    build: PathBuf,
    out: PathBuf,
}

impl Recipe {
    pub(crate) fn prepare(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let cache = runner.unit_cache.clone()?;
        if sharing::policy(runner, unit) == BuildCacheSharing::Local {
            return None;
        }
        let bcx = runner.bcx;
        let trust = bcx.gctx.cli_unstable().build_cache_script.as_ref()?;
        let name = unit.pkg.name().as_str();
        if !unit.mode.is_run_custom_build() || !trust.packages.contains(name) {
            return None;
        }
        let root = unit.pkg.root();
        let package_path = root.strip_prefix(bcx.ws.root()).ok()?;
        let build = bcx.ws.build_dir().into_path_unlocked();
        // Exclude incoming metadata and artifact dependencies. In extended
        // mode we also bind linked build dependencies to the request.
        let [dep] = runner.unit_deps(unit) else {
            return None;
        };
        if !dep.unit.target.is_custom_build()
            || (trust.inputs.is_empty() && !runner.unit_deps(&dep.unit).is_empty())
            || !bcx.ws.is_member(&unit.pkg)
            || !unit.pkg.package_id().source_id().is_path()
            || unit.pkg.manifest().links().is_some()
            || unit.pkg.manifest().metabuild().is_some()
            || package_path.as_os_str().is_empty()
            || build.starts_with(root)
            || bcx.ws.target_dir().as_path_unlocked().starts_with(root)
            || bcx.rustc().wrapper.is_some()
            || bcx.rustc().workspace_wrapper.is_some()
        {
            tracing::trace!("script cache bypass: unsupported script");
            return None;
        }
        let mut key = KeyHasher::new("cargo-workspace-script-v1");
        key.str_field("package", name);
        key.field("relative", package_path.as_os_str().as_encoded_bytes());
        key.str_field("version", &unit.pkg.version().to_string());
        key.str_field("unit", &runner.files().metadata(unit).unit_id().to_string());
        key.str_field("compiler", &bcx.rustc().verbose_version);
        // Sort before resolution so moving a workspace relative to an
        // external tool cannot change the binding between paths and digests.
        let mut declared = trust.inputs.clone();
        let generator = if let Some(identity) = trust.generator {
            let dependencies =
                generator::bind_dependencies(runner, &dep.unit, &mut declared, &mut key)?;
            use crate::workspace::features::GeneratorPin;
            let generator = match identity {
                GeneratorPin::Implementation(id) => {
                    key.hash_field("generator", b"", id);
                    Generator::Pinned(dependencies)
                }
                GeneratorPin::Closure(id) => {
                    key.hash_field("closed-generator", b"", id);
                    Generator::Closed(dependencies)
                }
            };
            key.str_field(
                "build-unit",
                &runner.files().metadata(&dep.unit).unit_id().to_string(),
            );
            generator
        } else {
            let executable = runner
                .files()
                .build_script_dir(&dep.unit)
                .join(unit.target.crate_name())
                .with_extension(std::env::consts::EXE_EXTENSION);
            Generator::Executable(executable)
        };
        let mut inputs = Vec::new();
        for path in &declared {
            if !path.is_absolute() && !relative(path) {
                return None;
            }
            let input = bcx.ws.root().join(path);
            if input.starts_with(&build)
                || build.starts_with(&input)
                || input.starts_with(bcx.ws.target_dir().as_path_unlocked())
                || bcx.ws.target_dir().as_path_unlocked().starts_with(&input)
                || path.is_absolute() && input.starts_with(bcx.ws.root())
            {
                return None;
            }
            key.field("input", path.as_os_str().as_encoded_bytes());
            inputs.push(input);
        }
        Some(Self {
            cache,
            key: key.finish_key(),
            generator,
            inputs,
            workspace: bcx.ws.root().to_owned(),
            home: bcx.gctx.cargo_home().as_path_unlocked().to_owned(),
            package: root.to_owned(),
            build,
            out: runner.files().out_dir(unit),
        })
    }

    /// Planning may cut the executable edge only for an independently
    /// reproducible generator. This probe never installs an output. The
    /// worker must resolve the very same manifest under the normal writer.
    pub(crate) fn planned_entry(&self, cmd: &ProcessBuilder) -> Option<Planned> {
        let dependencies = match &self.generator {
            Generator::Executable(_) => return None,
            Generator::Pinned(deps) if !deps.ready_at_planning() => return None,
            Generator::Pinned(deps) | Generator::Closed(deps) => deps,
        };
        let store = &self.cache.store;
        let index = store.current_index(self.key).ok()?;
        if index.candidates.is_empty() {
            return None;
        }
        let mut dep_info = self.inputs.clone();
        dep_info.push(self.package.clone());
        let digest = self.command_digest_with(cmd, |path| dep_info.push(path.to_owned()))?;
        for candidate in index.candidates {
            if candidate.request != Some(digest)
                || !candidate.files.is_empty()
                || candidate.env.iter().any(|var| {
                    !valid_env_name(&var.name) || var.value_hash != env_digest(cmd, &var.name)
                })
            {
                continue;
            }
            if let crate::shared_storage::store::LoadedManifest::Found(_pin, manifest) =
                store.load_manifest::<Manifest>(candidate.entry)
                && manifest.request == digest
                && manifest.env == candidate.env
                && let Some(evidence) = manifest.planning
                && let Some(reports) = dependencies.reports(evidence)
            {
                tracing::trace!(entry = %candidate.entry, "verified generator plan");
                return Some(Planned {
                    entry: candidate.entry,
                    dep_info,
                    reports,
                });
            }
        }
        None
    }

    pub(crate) fn lookup_key(&self) -> LookupKey {
        self.key
    }

    // Take the entire package, including directory membership. This covers
    // absent watched files and watches first announced after the script ran.
    fn input_digest(&self, mut visit: impl FnMut(&Path)) -> Option<ContentHash> {
        // Only finished producers and explicitly immutable external tools
        // may share artifact digests. Always reread editable workspace inputs.
        let mut buffer = [0; 64 * 1024];
        self.input_digest_with(|path| {
            visit(path);
            if matches!(&self.generator, Generator::Executable(exe) if path == exe)
                || !path.starts_with(&self.workspace)
            {
                self.cache
                    .artifacts
                    .digest(path, &self.cache.store.layout.root)
            } else {
                digest_with_buffer(fs::File::open(path).ok()?, &mut buffer)
            }
        })
    }

    pub(super) fn input_digest_with(
        &self,
        mut digest: impl FnMut(&Path) -> Option<ContentHash>,
    ) -> Option<ContentHash> {
        let mut hash = KeyHasher::new("script-inputs-v1");
        hash.hash_field("index", b"", self.lookup_key().as_hash());
        match &self.generator {
            Generator::Executable(path) => hash.hash_field("executable", b"", digest(path)?),
            Generator::Pinned(dependencies) => dependencies.hash_outputs(&mut hash, &mut digest)?,
            Generator::Closed(_) => {}
        }
        self.hash_inputs(&mut hash, &mut digest)?;
        let tree = Tree::read(&self.package)?;
        for dir in tree.dirs {
            hash.field("dir", dir.as_os_str().as_encoded_bytes());
        }
        for path in tree.files {
            hash.hash_field(
                "file",
                path.as_os_str().as_encoded_bytes(),
                digest(&self.package.join(&path))?,
            );
        }
        Some(hash.finish_hash())
    }

    pub(crate) fn request(self, cmd: &ProcessBuilder) -> Option<Request> {
        if !empty_directory(&self.out) {
            tracing::trace!("script cache bypass: previous generated files");
            return None;
        }
        let digest = self.command_digest(cmd)?;
        tracing::trace!(request = %digest, "observed script cache request");
        Some(Request {
            recipe: self,
            digest,
        })
    }

    fn command_digest(&self, cmd: &ProcessBuilder) -> Option<ContentHash> {
        self.command_digest_with(cmd, |_| {})
    }

    fn command_digest_with(
        &self,
        cmd: &ProcessBuilder,
        visit: impl FnMut(&Path),
    ) -> Option<ContentHash> {
        let inputs = self.input_digest(visit)?;
        let mut hash = KeyHasher::new("script-command-v1");
        hash.hash_field("inputs", b"", inputs);
        // Cargo supplies target, host, profile, features and cfg. Inherited
        // reads are covered by the candidate's rerun-if-env-changed predicates.
        for (name, value) in cmd.get_envs() {
            if matches!(self.generator, Generator::Closed(_)) && name == "NUM_JOBS" {
                continue;
            }
            if !location_specific(name) {
                hash.opt_str_field(
                    "env",
                    name,
                    match value {
                        Some(value) => Some(value.to_str()?),
                        None => None,
                    },
                );
            }
        }
        for name in ["RUSTC", "RUSTDOC"] {
            let executable = paths::resolve_executable(Path::new(&cmd.get_env(name)?)).ok()?;
            hash.hash_field("tool", name.as_bytes(), file_digest(&executable)?);
        }
        if cmd.get_env("RUSTC_LINKER").is_some() {
            return None;
        }
        Some(hash.finish_hash())
    }

    fn portable(&self, text: &str) -> bool {
        !text.contains('\0')
            && [&self.workspace, &self.build, &self.home]
                .iter()
                .all(|root| root.to_str().is_some_and(|root| !text.contains(root)))
    }
}

fn location_specific(name: &str) -> bool {
    matches!(
        name,
        "OUT_DIR"
            | "CARGO_MANIFEST_DIR"
            | "CARGO_MANIFEST_PATH"
            | "CARGO_TRIM_PATHS_REMAP"
            | "CARGO_MAKEFLAGS"
            | "CARGO_HOME"
            | "CARGO_TARGET_DIR"
            | "CARGO_BUILD_BUILD_DIR"
    ) || name == paths::dylib_path_envvar()
}

fn empty_directory(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
        && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

fn valid_component(name: &OsStr) -> bool {
    !cfg!(windows)
        || name
            .to_str()
            .is_some_and(crate::shared_storage::valid_windows_component)
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| match part {
            Component::Normal(name) => valid_component(name),
            _ => false,
        })
        && path
            .to_str()
            .is_some_and(|s| !s.contains(['\n', '\r', '\0']))
}

const MAX_ENTRIES: usize = 4096;
const MAX_GENERATED_BYTES: u64 = 8 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct Tree {
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl Tree {
    fn read(root: &Path) -> Option<Self> {
        let mut tree = Self::default();
        if !root.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        for entry in walkdir::WalkDir::new(root).min_depth(1) {
            let entry = entry.ok()?;
            let path = entry.path().strip_prefix(root).ok()?;
            if !relative(path) || tree.files.len() + tree.dirs.len() >= MAX_ENTRIES {
                return None;
            }
            if entry.file_type().is_dir() {
                tree.dirs.push(path.to_owned());
            } else if entry.file_type().is_file() {
                tree.files.push(path.to_owned());
            } else {
                return None;
            }
        }
        // Sort only after enforcing the entry limit. Sorting during traversal
        // could buffer every sibling in an arbitrarily large directory.
        tree.dirs.sort_unstable();
        tree.files.sort_unstable();
        Some(tree)
    }
}

pub(crate) struct Request {
    recipe: Recipe,
    digest: ContentHash,
}

// Raw streams are the canonical representation of the parsed effects. Keep
// future watches separately so they can be checked against a fresh parse.
#[derive(Serialize, Deserialize)]
struct Manifest {
    #[serde(default)]
    planning: Option<generator::Evidence>,
    request: ContentHash,
    files: BTreeMap<PathBuf, StoredFile>,
    dirs: BTreeSet<PathBuf>,
    stdout: String,
    stderr: String,
    watched: Vec<PathBuf>,
    env: Vec<CandidateEnv>,
}

fn environment(cmd: &ProcessBuilder, parsed: &BuildOutput) -> Vec<CandidateEnv> {
    parsed
        .rerun_if_env_changed
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|name| CandidateEnv {
            name: name.clone(),
            value_hash: env_digest(cmd, name),
        })
        .collect()
}

impl Request {
    pub(crate) fn outcomes(&self) -> super::Admission<'_> {
        super::Admission {
            key: self.recipe.key,
            outcomes: &self.recipe.cache.scripts,
        }
    }

    pub(crate) fn record(
        self,
        cmd: &ProcessBuilder,
        stdout: &[u8],
        stderr: &[u8],
        parsed: &BuildOutput,
    ) -> CargoResult<Option<Publication>> {
        let recipe = &self.recipe;
        let store = &recipe.cache.store;
        let (Ok(stdout), Ok(stderr)) = (std::str::from_utf8(stdout), std::str::from_utf8(stderr))
        else {
            return Ok(None);
        };
        if stdout.len() + stderr.len() > MAX_STREAM_BYTES || !recipe.portable(stderr) {
            return Ok(None);
        }
        let Some(directives) = recipe.directives(stdout, parsed) else {
            return Ok(None);
        };
        if directives.stdout.len() + stderr.len() > MAX_STREAM_BYTES
            || recipe.command_digest(cmd) != Some(self.digest)
        {
            return Ok(None);
        }
        let Some(tree) = Tree::read(&recipe.out) else {
            return Ok(None);
        };
        let mut files = BTreeMap::new();
        for name in tree.files {
            let path = recipe.out.join(&name);
            let metadata = path.symlink_metadata()?;
            if metadata.permissions().readonly() || metadata.len() > MAX_GENERATED_BYTES {
                return Ok(None);
            }
            let text = fs::read_to_string(&path)?;
            if !recipe.portable(&text) {
                return Ok(None);
            }
            let object = store.store_object(&path, ContentHash::of_bytes(text.as_bytes()))?;
            files.insert(name, object.file);
        }
        let manifest = Manifest {
            planning: match &recipe.generator {
                Generator::Executable(_) => None,
                Generator::Pinned(deps) | Generator::Closed(deps) => deps.evidence(),
            },
            request: self.digest,
            files,
            dirs: tree.dirs.into_iter().collect(),
            stdout: directives.stdout,
            stderr: stderr.to_owned(),
            watched: directives.watched,
            env: environment(cmd, parsed),
        };
        let (entry, _pin) = store.write_manifest(&manifest)?;
        tracing::trace!(%entry, "recorded script cache candidate");
        Ok(Some(Publication {
            validation: None,
            cache: recipe.cache.clone(),
            key: recipe.key,
            candidate: Candidate {
                request: Some(self.digest),
                entry,
                files: Vec::new(),
                env: manifest.env,
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_tree_matches_manifest_order() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["a-b", "a/z", "a/b"] {
            fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        for file in ["a.txt", "a-b/x", "a/z/x", "a/b/x"] {
            fs::write(root.path().join(file), "data").unwrap();
        }
        let tree = Tree::read(root.path()).unwrap();
        assert_eq!(tree.dirs, ["a", "a/b", "a/z", "a-b"].map(PathBuf::from));
        assert_eq!(
            tree.files,
            ["a/b/x", "a/z/x", "a-b/x", "a.txt"].map(PathBuf::from)
        );
    }

    #[cfg(windows)]
    #[test]
    fn script_outputs_reject_windows_prefixes_devices_and_streams() {
        for name in [
            r"C:relative",
            r"C:\absolute",
            r"\\host\share\file",
            r"dir\aux.txt",
            r"dir\file:stream",
            r"dir\name.",
        ] {
            assert!(!relative(Path::new(name)), "{name}");
        }
        assert!(relative(Path::new(r"generated\file.rs")));
    }
}
