//! Evidence for explicitly trusted, deterministic workspace build scripts.
//!
//! This is not a sandbox. A package name on the command line is the user's
//! assertion that the script obeys the input and effect contract. In particular,
//! rerun directives alone cannot rule out network access or other side effects.

mod stage;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cargo_util::{ProcessBuilder, paths};
use serde::{Deserialize, Serialize};

use super::{
    BuildRunner, Candidate, CandidateEnv, ContentHash, KeyHasher, LookupKey, Publication,
    StoredFile, Unit, UnitCache, env_digest, file_digest, valid_env_name,
};
use crate::CargoResult;
use crate::compiler::BuildOutput;

pub(crate) struct Recipe {
    cache: Arc<UnitCache>,
    key: LookupKey,
    executable: PathBuf,
    package: PathBuf,
    workspace: PathBuf,
    home: PathBuf,
    build: PathBuf,
    out: PathBuf,
}

impl Recipe {
    pub(crate) fn prepare(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<Self> {
        let cache = runner.unit_cache.clone()?;
        if cache.excludes(unit) {
            return None;
        }
        let bcx = runner.bcx;
        let name = bcx.gctx.cli_unstable().build_cache_script.as_deref()?;
        if !unit.mode.is_run_custom_build() || name != unit.pkg.name().as_str() {
            return None;
        }
        let root = unit.pkg.root();
        let relative = root.strip_prefix(bcx.ws.root()).ok()?;
        let build = bcx.ws.build_dir().into_path_unlocked();
        // Exclude incoming metadata and native dependencies. The script
        // executable must be the only producer in the dependency closure.
        let [dep] = runner.unit_deps(unit) else {
            return None;
        };
        if !dep.unit.target.is_custom_build()
            || !runner.unit_deps(&dep.unit).is_empty()
            || !bcx.ws.is_member(&unit.pkg)
            || !unit.pkg.package_id().source_id().is_path()
            || unit.pkg.manifest().links().is_some()
            || unit.pkg.manifest().metabuild().is_some()
            || relative.as_os_str().is_empty()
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
        key.field("relative", relative.as_os_str().as_encoded_bytes());
        key.str_field("version", &unit.pkg.version().to_string());
        key.str_field("unit", &runner.files().metadata(unit).unit_id().to_string());
        key.str_field("compiler", &bcx.rustc().verbose_version);
        let executable = runner
            .files()
            .build_script_dir(&dep.unit)
            .join(unit.target.crate_name())
            .with_extension(std::env::consts::EXE_EXTENSION);
        Some(Self {
            cache,
            key: key.finish_key(),
            executable,
            workspace: bcx.ws.root().to_owned(),
            home: bcx.gctx.cargo_home().as_path_unlocked().to_owned(),
            package: root.to_owned(),
            build,
            out: runner.files().out_dir(unit),
        })
    }

    pub(crate) fn lookup_key(&self) -> LookupKey {
        self.key
    }

    // Take the entire package, including directory membership. This covers
    // absent watched files and watches first announced after the script ran.
    fn input_digest(&self) -> Option<ContentHash> {
        self.input_digest_with(file_digest)
    }

    pub(super) fn input_digest_with(
        &self,
        mut digest: impl FnMut(&Path) -> Option<ContentHash>,
    ) -> Option<ContentHash> {
        let mut hash = KeyHasher::new("script-inputs-v1");
        hash.hash_field("index", b"", self.lookup_key().as_hash());
        hash.hash_field("executable", b"", digest(&self.executable)?);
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
        let inputs = self.input_digest()?;
        let mut hash = KeyHasher::new("script-command-v1");
        hash.hash_field("inputs", b"", inputs);
        // Cargo supplies target, host, profile, features and cfg. Inherited
        // reads are covered by the candidate's rerun-if-env-changed predicates.
        for (name, value) in cmd.get_envs() {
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

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().all(|part| match part {
            Component::Normal(name) => {
                !cfg!(windows)
                    || name
                        .to_str()
                        .is_some_and(crate::shared_storage::valid_windows_component)
            }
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
    dirs: BTreeSet<PathBuf>,
    files: BTreeSet<PathBuf>,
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
                tree.dirs.insert(path.to_owned());
            } else if entry.file_type().is_file() {
                tree.files.insert(path.to_owned());
            } else {
                return None;
            }
        }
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
    request: ContentHash,
    files: BTreeMap<PathBuf, StoredFile>,
    dirs: BTreeSet<PathBuf>,
    stdout: String,
    stderr: String,
    watched: Vec<PathBuf>,
    env: Vec<CandidateEnv>,
}

fn supported(stdout: &str, parsed: &BuildOutput) -> bool {
    !parsed.rerun_if_changed.is_empty()
        && parsed.rerun_if_changed.iter().all(|path| relative(path))
        && parsed
            .rerun_if_env_changed
            .iter()
            .all(|name| valid_env_name(name) && !location_specific(name))
        && stdout.lines().all(|line| {
            let Some((key, _)) = line
                .strip_prefix("cargo::")
                .or_else(|| line.strip_prefix("cargo:"))
                .and_then(|line| line.split_once('='))
            else {
                return false;
            };
            matches!(
                key,
                "rerun-if-changed"
                    | "rerun-if-env-changed"
                    | "rustc-env"
                    | "rustc-cfg"
                    | "rustc-check-cfg"
                    | "warning"
            )
        })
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
        if !supported(stdout, parsed)
            || !recipe.portable(stdout)
            || !recipe.portable(stderr)
            || stdout.len() + stderr.len() > MAX_STREAM_BYTES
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
            request: self.digest,
            files,
            dirs: tree.dirs,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            watched: parsed.rerun_if_changed.clone(),
            env: environment(cmd, parsed),
        };
        let (entry, _pin) = store.write_manifest(&manifest)?;
        tracing::trace!(%entry, "recorded script cache candidate");
        Ok(Some(Publication {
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;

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
