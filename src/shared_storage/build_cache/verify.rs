//! Compare restored macro expansions with a private rebuild.
//!
//! Observation cannot reveal every input of a macro. Compile a copy of the
//! package at another path, with a different environment. An expansion that
//! depends on either of them then differs from the restored result.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use cargo_util::{ProcessBuilder, paths};
use cargo_util_terminal::report::{Group, Level};
use serde::Deserialize;

use super::environment::COMPILER_ENVIRONMENT;
use super::stage::Staged;
use super::{Recipe, Request};
use crate::workspace::PackageId;
use crate::{CargoResult, GlobalContext};

/// The restored results that `build-cache.verify` selects.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Selection {
    /// Results of compilations that can expand a procedural macro.
    Macros,
}

/// The relation between a restored result and its rebuild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Comparison {
    Equal,
    Different,
    /// The rebuild failed, or its outputs differ even for equal inputs.
    Unavailable,
}

/// Verification during one build.
pub(super) struct Verification {
    selection: Selection,
    equal: AtomicUsize,
    unavailable: AtomicUsize,
    different: Mutex<Vec<Difference>>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Difference {
    package: PackageId,
    macros: Vec<String>,
}

impl Verification {
    pub(super) fn new(gctx: &GlobalContext) -> CargoResult<Option<Self>> {
        let selection = gctx.get::<Option<Selection>>(["build-cache", "verify"])?;
        Ok(selection.map(|selection| Self {
            selection,
            equal: AtomicUsize::new(0),
            unavailable: AtomicUsize::new(0),
            different: Mutex::default(),
        }))
    }

    pub(super) fn summarize(&self, gctx: &GlobalContext) -> CargoResult<()> {
        let equal = self.equal.load(Ordering::Relaxed);
        let unavailable = self.unavailable.load(Ordering::Relaxed);
        let different = self.different.lock().unwrap();
        for Difference { package, macros } in different.iter().collect::<BTreeSet<_>>() {
            let title = format!("a cached result of `{package}` differs from a rebuild");
            let report = Group::with_title(Level::WARNING.primary_title(title))
                .element(Level::NOTE.message(format!(
                    "the rebuild used another path and environment, which can affect \
                     these macros: {}",
                    macros.join(", ")
                )))
                .element(Level::HELP.message(
                    "set `share = false` for the macro in \
                     `[workspace.build-cache.package.<name>]`",
                ));
            gctx.shell().print_report(&[report], false)?;
        }
        if equal + unavailable + different.len() == 0 {
            let title = "`build-cache.verify` had no restored macro expansions to compare";
            let report = Group::with_title(Level::WARNING.primary_title(title)).element(
                Level::HELP.message("select an empty `--target-dir` to restore the results again"),
            );
            return gctx.shell().print_report(&[report], false);
        }
        gctx.shell().status(
            "Verified",
            format!(
                "restored macro expansions: {equal} equal, {} different, \
                 {unavailable} not comparable",
                different.len()
            ),
        )
    }
}

impl Request {
    /// Rebuild a restored result if the user asked for its verification.
    pub(crate) fn verify(
        &self,
        cmd: &ProcessBuilder,
        package: PackageId,
        restored: &Staged,
    ) -> Option<Comparison> {
        let verification = self.recipe.cache.verification.as_ref()?;
        match verification.selection {
            Selection::Macros if self.recipe.dependencies.macros().is_empty() => return None,
            Selection::Macros => {}
        }
        let comparison = self.rebuild(cmd, restored).unwrap_or_else(|error| {
            tracing::debug!(%error, "could not rebuild a restored result");
            Comparison::Unavailable
        });
        tracing::debug!(?comparison, key = %self.recipe.key, "build cache verified");
        match comparison {
            Comparison::Equal => {
                verification.equal.fetch_add(1, Ordering::Relaxed);
            }
            Comparison::Unavailable => {
                verification.unavailable.fetch_add(1, Ordering::Relaxed);
            }
            Comparison::Different => {
                let macros = self.recipe.dependencies.macros().names();
                let difference = Difference { package, macros };
                verification.different.lock().unwrap().push(difference);
            }
        }
        Some(comparison)
    }

    fn rebuild(&self, cmd: &ProcessBuilder, restored: &Staged) -> CargoResult<Comparison> {
        let recipe = &self.recipe;
        let Some(evidence) = Evidence::select(recipe) else {
            return Ok(Comparison::Unavailable);
        };
        let dir = tempfile::Builder::new()
            .prefix("cargo-build-cache-verify")
            .tempdir()?;
        let copy = Copy::new(recipe, dir.path())?;
        self.copy_package(&copy.package)?;
        // The compiler reads the source of some macros of a dependency. An
        // incremental compilation can skip this, so don't rely on the files
        // recorded with the result.
        for source in recipe.dependencies.mutable_sources() {
            if let Some(destination) = copy.path(recipe, source) {
                self.link_dependency(source, &destination)?;
            }
        }

        let projection = self.project(cmd)?;
        let mut cmd = projection
            .as_ref()
            .map_or(cmd, |view| &view.command)
            .clone();
        copy.relocate(&mut cmd, recipe)?;
        self.change_environment(&mut cmd, &copy, restored)?;
        cmd.exec_with_output()?;

        for name in evidence.files {
            if !paths::read_bytes(&restored.dir.path().join(name))?
                .eq(&paths::read_bytes(&copy.output.join(name))?)
            {
                return Ok(Comparison::Different);
            }
        }
        Ok(Comparison::Equal)
    }

    /// Recreate exactly the files that the request covers.
    fn copy_package(&self, destination: &Path) -> CargoResult<()> {
        paths::create_dir_all(destination)?;
        for file in self.sources.files.keys() {
            let copy = destination.join(file);
            paths::create_dir_all(copy.parent().unwrap())?;
            paths::copy(self.recipe.package.join(file), copy)?;
        }
        Ok(())
    }

    /// Make the files of a dependency available next to the copy.
    fn link_dependency(&self, source: &Path, destination: &Path) -> CargoResult<()> {
        if source == self.recipe.package || source.starts_with(&self.recipe.build) {
            return Ok(());
        }
        if !destination.exists() {
            paths::create_dir_all(destination.parent().unwrap())?;
            return paths::link_or_copy(source, destination);
        }
        // One package can contain another.
        if destination.is_dir() && !destination.is_symlink() {
            for entry in std::fs::read_dir(source)? {
                let entry = entry?;
                self.link_dependency(&entry.path(), &destination.join(entry.file_name()))?;
            }
        }
        Ok(())
    }

    /// Remove inherited variables that the restored result does not depend on,
    /// because another worktree can have different values for them.
    fn change_environment(
        &self,
        cmd: &mut ProcessBuilder,
        copy: &Copy,
        restored: &Staged,
    ) -> CargoResult<()> {
        cmd.env("CARGO_BUILD_CACHE_VERIFICATION", &copy.cwd);
        if self.recipe.product.links_host_tool() {
            // The host link identity covers the variables of the linker.
            return Ok(());
        }
        // The compiler or a dynamic library can need these to start.
        const KEPT: [&str; 4] = ["HOME", "PATH", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"];
        let mentioned = (self.recipe.mentioned_environment(cmd))
            .ok_or_else(|| anyhow::anyhow!("macro libraries changed"))?;
        let inherited = &self.recipe.cache.inherited;
        for name in inherited.keys_str() {
            if KEPT.contains(&name)
                || COMPILER_ENVIRONMENT.contains(&name)
                || name == paths::dylib_path_envvar()
                || cmd.get_envs().contains_key(name)
                || restored.environment.contains(name)
            {
                continue;
            }
            if !mentioned.contains(OsStr::new(name)) {
                cmd.env_remove(name);
            } else if let Some(value) = inherited.get_env_os(name)
                && let Some(value) = copy.path(&self.recipe, Path::new(value))
            {
                cmd.env(name, value);
            }
        }
        cmd.env("TMPDIR", &copy.temporary);
        Ok(())
    }
}

/// Files that show whether two compilations expanded to the same code.
struct Evidence<'a> {
    files: Vec<&'a Path>,
}

impl<'a> Evidence<'a> {
    fn select(recipe: &'a Recipe) -> Option<Self> {
        let outputs = || recipe.outputs.iter().map(PathBuf::as_path);
        // Metadata contains a hash of all code of the crate. It does not
        // depend on the partitioning of an incremental compilation.
        let metadata: Vec<_> = outputs()
            .filter(|name| name.extension() == Some(OsStr::new("rmeta")))
            .collect();
        if !metadata.is_empty() {
            return Some(Self { files: metadata });
        }
        (recipe.incremental.is_none()).then(|| Self {
            files: outputs().collect(),
        })
    }
}

/// The directories of a rebuild.
struct Copy {
    cwd: PathBuf,
    package: PathBuf,
    output: PathBuf,
    incremental: PathBuf,
    temporary: PathBuf,
}

impl Copy {
    fn new(recipe: &Recipe, dir: &Path) -> CargoResult<Self> {
        let cwd = dir.join("workspace");
        let copy = Self {
            package: paths::normalize_path(&cwd.join(recipe.package.strip_prefix(&recipe.cwd)?)),
            output: dir.join("output"),
            incremental: dir.join("incremental"),
            temporary: dir.join("temporary"),
            cwd,
        };
        paths::create_dir_all(&copy.output)?;
        paths::create_dir_all(&copy.temporary)?;
        Ok(copy)
    }

    /// Return the copy of a path in the package or the working directory.
    fn path(&self, recipe: &Recipe, path: &Path) -> Option<PathBuf> {
        // The build directory is often inside the workspace.
        if path.starts_with(&recipe.build) {
            return None;
        }
        [(&recipe.package, &self.package), (&recipe.cwd, &self.cwd)]
            .into_iter()
            .find_map(|(from, to)| {
                Some(paths::normalize_path(
                    &to.join(path.strip_prefix(from).ok()?),
                ))
            })
    }

    /// Point a command at the copy. This follows the positions of paths that
    /// a request accepts.
    fn relocate(&self, cmd: &mut ProcessBuilder, recipe: &Recipe) -> CargoResult<()> {
        let mut args: Vec<OsString> = Vec::new();
        let mut relocated = Vec::new();
        let mut originals = cmd.get_args();
        while let Some(arg) = originals.next() {
            let value = arg.to_str().unwrap_or_default();
            if value == "--out-dir" {
                originals.next();
                args.extend([arg.clone(), self.output.clone().into()]);
            } else if value.starts_with("incremental=") {
                let mut arg = OsString::from("incremental=");
                arg.push(&self.incremental);
                args.push(arg);
            } else if let Some(rule) = value.strip_prefix("--remap-path-prefix=")
                && let Some((from, to)) = rule.rsplit_once('=')
            {
                // The rule still applies to the sources of dependencies, whose
                // macros can expand in the package.
                args.push(arg.clone());
                let from = Path::new(from);
                if let Some(from) = self.path(recipe, from) {
                    relocated.push(remap(&from, Path::new(to)));
                } else if let Ok(suffix) = recipe.package.strip_prefix(from) {
                    // Such as the directory with all packages of a registry.
                    relocated.push(remap(&self.package, &Path::new(to).join(suffix)));
                }
            } else if Path::new(arg) == recipe.source
                && let Some(source) = self.path(recipe, &recipe.source)
            {
                args.push(source.into());
            } else {
                args.push(arg.clone());
            }
        }
        let environment: BTreeMap<_, _> = cmd
            .get_envs()
            .iter()
            .filter_map(|(name, value)| {
                let copy = self.path(recipe, Path::new(value.as_ref()?))?;
                Some((name.clone(), copy))
            })
            .collect();
        drop(originals);
        // The last matching rule applies.
        args.append(&mut relocated);
        cmd.args_replace(&args).cwd(&self.cwd);
        for (name, value) in environment {
            cmd.env(&name, value);
        }
        Ok(())
    }
}

/// Return the argument that makes rustc record `to` in place of `from`.
fn remap(from: &Path, to: &Path) -> OsString {
    let mut arg = OsString::from("--remap-path-prefix=");
    arg.push(from);
    arg.push("=");
    arg.push(to);
    arg
}
