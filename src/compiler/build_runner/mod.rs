//! [`BuildRunner`] is the mutable state used during the build process.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, bail};
use cargo_util::collections::{HashMap, HashSet};
use cargo_util::paths;
use cargo_util_terminal::report::{Level, Message};
use filetime::FileTime;
use itertools::Itertools;
use jobserver::Client;

use super::RustdocFingerprint;
use super::custom_build::{self, BuildDeps, BuildScriptOutputs, BuildScripts};
use super::fingerprint::{Checksum, Fingerprint, FingerprintLog, Reuse};
use super::job_queue::JobQueue;
use super::layout::{ArtifactDirUse, BuildDirUse, Layout};
use super::lto::Lto;
use super::unit_graph::UnitDep;
use super::unused_deps::UnusedDepState;
use super::{BuildContext, Compilation, CompileKind, CompileMode, Executor, FileFlavor};
use crate::compiler::compilation::{self, UnitOutput};
use crate::compiler::inspection::UnitKeys;
use crate::compiler::layout::BuildDirAccess;
use crate::compiler::locking::{GuardBudget, Recovery, RetryReason, UnitLocks};
use crate::compiler::{self, Unit, UnitIndex, UserIntent, artifact};
use crate::util::cache_lock::CacheLockMode;
use crate::util::errors::CargoResult;
use crate::workspace::PackageId;

mod compilation_files;
#[cfg(test)]
mod tests;
use self::compilation_files::CompilationFiles;

pub use self::compilation_files::{Metadata, OutputFile, UnitHash};

/// A root whose output is collected in the final compilation result.
pub(super) enum CollectedOutput {
    Test,
    Binary,
    Cdylib,
}

impl CollectedOutput {
    pub(super) fn for_unit(unit: &Unit) -> Option<Self> {
        if unit.mode == CompileMode::Test {
            Some(Self::Test)
        } else if unit.target.is_executable() {
            Some(Self::Binary)
        } else if unit.target.is_cdylib() {
            Some(Self::Cdylib)
        } else {
            None
        }
    }
}

enum CommandPreparation {
    Eager,
    Deferred,
}

/// Collection of all the stuff that is needed to perform a build.
///
/// Different from the [`BuildContext`], `Context` is a _mutable_ state used
/// throughout the entire build process. Everything is coordinated through this.
///
/// [`BuildContext`]: crate::compiler::BuildContext
pub struct BuildRunner<'a, 'gctx> {
    /// Mostly static information about the build task.
    pub bcx: &'a BuildContext<'a, 'gctx>,
    build_dir_use: BuildDirUse,
    /// Only the built-in executor can postpone command construction without
    /// changing when clients see their initialization callbacks.
    command_preparation: CommandPreparation,
    /// Only the built-in executor may substitute a cached compilation.
    pub(crate) unit_cache: Option<Arc<crate::shared_storage::build_cache::UnitCache>>,
    /// A large collection of information about the result of the entire compilation.
    pub compilation: Compilation<'gctx>,
    /// Output from build scripts, updated after each build script runs.
    pub build_script_outputs: Arc<Mutex<BuildScriptOutputs>>,
    /// Dependencies (like rerun-if-changed) declared by a build script.
    /// This is *only* populated from the output from previous runs.
    /// If the build script hasn't ever been run, then it must be run.
    pub build_explicit_deps: HashMap<Unit, BuildDeps>,
    /// Previous run observations, including scripts awaiting read access.
    pub(super) previous_runs: HashMap<Unit, custom_build::PreviousRun>,
    /// Fingerprints used to detect if a unit is out-of-date.
    pub fingerprints: HashMap<Unit, Arc<Fingerprint>>,
    /// Pending build analysis records shared by both attempts.
    pub(super) fingerprint_log: Option<Box<FingerprintLog<'a>>>,
    /// Cache of file mtimes to reduce filesystem hits.
    pub mtime_cache: HashMap<PathBuf, FileTime>,
    /// Cache of file checksums to reduce filesystem reads.
    pub checksum_cache: HashMap<PathBuf, Checksum>,
    /// Cache of canonical path aliases used by path remapping.
    /// Assumes path resolution remains stable during the build.
    pub(super) canonical_path_alias_cache: RefCell<HashMap<PathBuf, Option<PathBuf>>>,
    /// A set used to track which units have been compiled.
    /// A unit may appear in the job graph multiple times as a dependency of
    /// multiple packages, but it only needs to run once.
    pub compiled: HashSet<Unit>,
    /// Exactly the script results whose executable edge can be omitted.
    pub(crate) planned_scripts: HashMap<Unit, crate::shared_storage::build_cache::script::Planned>,
    /// Linking information for each `Unit`.
    /// See `build_map` for details.
    pub build_scripts: HashMap<Unit, Arc<BuildScripts>>,
    /// Job server client to manage concurrency with other processes.
    pub jobserver: Client,
    /// "Primary" packages are the ones the user selected on the command-line
    /// with `-p` flags. If no flags are specified, then it is the defaults
    /// based on the current directory and the default workspace members.
    primary_packages: HashSet<PackageId>,
    /// Declared before `files` so that all unit guards drop before the
    /// layout guards, including on planning errors and unwind.
    pub(super) locks: UnitLocks,
    /// Only populated for paths that triggered a collision diagnostic.
    pub(super) collisions: HashMap<Unit, HashSet<PathBuf>>,
    /// Protected publication evidence for jobs that released their planning lock.
    pub(super) reuse: Reuse,
    /// An abstraction of the files and directories that will be generated by
    /// the compilation. This is `None` until after `unit_dependencies` has
    /// been computed.
    files: Option<CompilationFiles<'a, 'gctx>>,

    /// A set of units which are compiling rlibs and are expected to produce
    /// metadata files in addition to the rlib itself.
    rmeta_required: HashSet<Unit>,

    /// Map of the LTO-status of each unit. This indicates what sort of
    /// compilation is happening (only object, only bitcode, both, etc), and is
    /// precalculated early on.
    pub lto: HashMap<Unit, Lto>,

    /// Map of Doc/Docscrape units to metadata for their -Cmetadata flag.
    /// See `Context::find_metadata_units` for more details.
    pub metadata_for_doc_units: HashMap<Unit, Metadata>,

    /// Set of metadata of Docscrape units that fail before completion, e.g.
    /// because the target has a type error. This is in an Arc<Mutex<..>>
    /// because it is continuously updated as the job progresses.
    pub failed_scrape_units: Arc<Mutex<HashSet<UnitHash>>>,

    pub unused_dep_state: UnusedDepState,

    /// The hashes of the unit outputs (not the individual objects) that were used
    /// during the build.
    pub object_storage_outputs: BTreeSet<String>,
}

enum BuildAttemptOutcome<'a, 'gctx> {
    Complete {
        compilation: Compilation<'gctx>,
    },
    RetryExclusively {
        recovery: Recovery,
        collisions: HashMap<Unit, HashSet<PathBuf>>,
        jobserver: Client,
        fingerprint_log: Option<Box<FingerprintLog<'a>>>,
    },
}

impl<'a, 'gctx> BuildRunner<'a, 'gctx> {
    /// The requested locking policy for this compilation attempt.
    pub(super) fn build_dir_use(&self) -> BuildDirUse {
        self.build_dir_use
    }

    /// A caller-supplied executor and a mandatory command both require
    /// eager preparation. A key without lock support cannot be promoted.
    pub(super) fn can_defer_command(&self, index: UnitIndex) -> bool {
        matches!(self.command_preparation, CommandPreparation::Deferred)
            && self.reuse.is_candidate(index)
            && (self.locks.is_busy(index) || self.locks.holds_guard(index))
    }

    /// A fix server and its compiler wrapper are consumed by one build.
    fn default_build_dir_use(bcx: &BuildContext<'_, '_>) -> BuildDirUse {
        if bcx.build_config.primary_unit_rustc.is_some()
            || bcx
                .build_config
                .rustfix_diagnostic_server
                .borrow()
                .is_some()
        {
            BuildDirUse::Exclusive
        } else {
            BuildDirUse::from_gctx(bcx.gctx)
        }
    }

    pub fn new(bcx: &'a BuildContext<'a, 'gctx>) -> CargoResult<Self> {
        // Load up the jobserver that we'll use to manage our parallelism. This
        // is the same as the GNU make implementation of a jobserver, and
        // intentionally so! It's hoped that we can interact with GNU make and
        // all share the same jobserver.
        //
        // Note that if we don't have a jobserver in our environment then we
        // create our own, and we create it with `n` tokens, but immediately
        // acquire one, because one token is ourself, a running process.
        let jobserver = match bcx.gctx.jobserver_from_env() {
            Some(c) => c.clone(),
            None => {
                let client =
                    Client::new(bcx.jobs() as usize).context("failed to create jobserver")?;
                client.acquire_raw()?;
                client
            }
        };

        Self::with_jobserver(bcx, Self::default_build_dir_use(bcx), jobserver)
    }

    fn with_jobserver(
        bcx: &'a BuildContext<'a, 'gctx>,
        build_dir_use: BuildDirUse,
        jobserver: Client,
    ) -> CargoResult<Self> {
        Ok(Self {
            bcx,
            build_dir_use,
            command_preparation: CommandPreparation::Eager,
            unit_cache: None,
            compilation: Compilation::new(bcx)?,
            build_script_outputs: Arc::new(Mutex::new(BuildScriptOutputs::default())),
            build_explicit_deps: HashMap::default(),
            previous_runs: HashMap::default(),
            fingerprints: HashMap::default(),
            fingerprint_log: None,
            mtime_cache: HashMap::default(),
            checksum_cache: HashMap::default(),
            canonical_path_alias_cache: RefCell::default(),
            compiled: HashSet::default(),
            planned_scripts: HashMap::default(),
            build_scripts: HashMap::default(),
            jobserver,
            primary_packages: HashSet::default(),
            files: None,
            rmeta_required: HashSet::default(),
            lto: HashMap::default(),
            metadata_for_doc_units: HashMap::default(),
            failed_scrape_units: Arc::new(Mutex::new(HashSet::default())),
            unused_dep_state: UnusedDepState::new(bcx),
            locks: UnitLocks::default(),
            collisions: HashMap::default(),
            reuse: Reuse::default(),
            object_storage_outputs: BTreeSet::new(),
        })
    }

    /// Dry-run the compilation without actually running it.
    ///
    /// This is expected to collect information like the location of output artifacts.
    /// Please keep in sync with non-compilation part in [`BuildRunner::compile`].
    pub fn dry_run(mut self) -> CargoResult<Compilation<'gctx>> {
        let _lock = self
            .bcx
            .gctx
            .acquire_package_cache_lock(CacheLockMode::Shared)?;
        self.lto = super::lto::generate(self.bcx)?;
        self.prepare_units()?;
        self.prepare()?;
        self.check_collisions()?;

        for unit in &self.bcx.roots {
            self.collect_tests_and_executables(unit)?;
        }

        Ok(self.compilation)
    }

    /// Starts compilation, waits for it to finish, and returns information
    /// about the result of compilation.
    ///
    /// See [`ops::cargo_compile`] for a higher-level view of the compile process.
    ///
    /// [`ops::cargo_compile`]: crate::ops::cargo_compile
    #[tracing::instrument(skip_all)]
    pub fn compile(self, exec: &Arc<dyn Executor>) -> CargoResult<Compilation<'gctx>> {
        let bcx = self.bcx;
        // Both attempts use the same resolved packages. Keep their sources
        // protected even while replacing the runner and its directory locks.
        let _cache_lock = bcx.gctx.acquire_package_cache_lock(CacheLockMode::Shared)?;
        let unit_cache = self.unit_cache.clone();
        match self.compile_attempt(exec, None)? {
            BuildAttemptOutcome::Complete { compilation } => Ok(compilation),
            BuildAttemptOutcome::RetryExclusively {
                recovery,
                collisions,
                jobserver,
                fingerprint_log,
            } => {
                // The first attempt has drained its workers and released its
                // unit and directory locks.
                bcx.gctx.shell().verbose(|shell| {
                    shell.status(
                        "Retrying",
                        format!(
                            "build with exclusive directory access due to {}",
                            recovery.reason
                        ),
                    )
                })?;
                // Keep the caller's jobserver pool and implicit slot.
                let mut runner = Self::with_jobserver(bcx, BuildDirUse::Exclusive, jobserver)?;
                if let Some(cache) = &unit_cache {
                    cache.reset_attempt();
                }
                runner.unit_cache = unit_cache;
                runner.collisions = collisions;
                runner.fingerprint_log = fingerprint_log;
                match runner.compile_attempt(exec, Some(recovery))? {
                    BuildAttemptOutcome::Complete { compilation } => Ok(compilation),
                    BuildAttemptOutcome::RetryExclusively {
                        recovery: retry, ..
                    } => {
                        anyhow::bail!("exclusive build requested another retry: {}", retry.reason)
                    }
                }
            }
        }
    }

    fn compile_attempt(
        mut self,
        exec: &Arc<dyn Executor>,
        recovery: Option<Recovery>,
    ) -> CargoResult<BuildAttemptOutcome<'a, 'gctx>> {
        self.lto = super::lto::generate(self.bcx)?;
        self.prepare_units()?;
        let prefetch = self
            .unit_cache
            .clone()
            .filter(|cache| recovery.is_none() && cache.has_provider());
        let allow_preflight = recovery.is_none();
        if let Some(recovery) = recovery {
            self.require_exclusive(&recovery.reason)?;
            self.locks.recover(recovery, self.files().layouts().count());
        } else if self.build_dir_use() == BuildDirUse::FineGrained {
            self.fingerprint_log = self
                .bcx
                .logger
                .map(|logger| Box::new(FingerprintLog::new(logger)));
            let keys = UnitKeys::register(&self);
            let budget = self.guard_budget(keys.len());
            if let Some(reason) = self.locks.inspect(keys, budget)? {
                return Ok(self.retry(reason));
            }
        }

        self.prepare()?;
        // A retry uses the same graph and output paths. Reuse any
        // collisions already reported for them.
        if self.collisions.is_empty() {
            self.check_collisions()?;
        }
        self.compute_metadata_for_doc_units();

        // We need to make sure that if there were any previous docs already compiled,
        // they were compiled with the same Rustc version that we're currently using.
        // See the function doc comment for more.
        if self.bcx.build_config.intent.is_doc() {
            RustdocFingerprint::check_rustdoc_fingerprint(&self)?
        }

        let skipped = if allow_preflight {
            custom_build::plan_generators(&mut self)
        } else {
            0
        };
        let mut queue = JobQueue::new(self.bcx, skipped);
        custom_build::build_map(&mut self)?;
        if let super::PlanOutcome::RetryForSkippedInput =
            super::plan(&mut self, &mut queue, exec, prefetch.as_deref())?
        {
            return Ok(self.retry(RetryReason::SkippedInput));
        }

        // Now that we've got the full job queue and we've done all our
        // fingerprint analysis to determine what to run, bust all the memoized
        // fingerprint hashes to ensure that during the build they all get the
        // most up-to-date values. In theory we only need to bust hashes that
        // transitively depend on a dirty build script, but it shouldn't matter
        // that much for performance anyway.
        for fingerprint in self.fingerprints.values() {
            fingerprint.clear_memoized();
        }

        // Now that we've figured out everything that we're going to do, do it!
        if let Some(reason) = queue.execute(&mut self)? {
            return Ok(self.retry(reason));
        }

        Ok(BuildAttemptOutcome::Complete {
            compilation: self.compilation,
        })
    }

    pub(crate) fn compile_default(mut self) -> CargoResult<Compilation<'gctx>> {
        let exec: Arc<dyn Executor> = Arc::new(super::DefaultExecutor);
        if self.build_dir_use == BuildDirUse::FineGrained {
            self.command_preparation = CommandPreparation::Deferred;
        }
        if self.bcx.gctx.cli_unstable().build_cache {
            self.unit_cache =
                crate::shared_storage::build_cache::UnitCache::new(self.bcx.gctx)?.map(Arc::new);
        }
        // Keep the persistence worker alive across both attempts. Flush
        // after the runners and their unit guards are gone, including on
        // errors and before a caller can replace the process with a binary.
        let cache = self.unit_cache.clone();
        let gctx = self.bcx.gctx;
        let result = self.compile(&exec);
        if let Some(cache) = &cache {
            cache.report_verification(gctx)?;
        }
        let result = result?;
        if let Some(cache) = cache {
            cache.finish(gctx)?;
        }
        Ok(result)
    }

    /// Collect the result before reporting success, with all late inputs protected.
    pub(super) fn finalize(&mut self) -> CargoResult<()> {
        // Add `OUT_DIR` to env vars if unit has a build script.
        let units_with_build_script = &self
            .bcx
            .roots
            .iter()
            .filter(|unit| self.build_scripts.contains_key(unit))
            .dedup_by(|x, y| x.pkg.package_id() == y.pkg.package_id())
            .collect::<Vec<_>>();
        for unit in units_with_build_script {
            for dep in &self.bcx.unit_graph[unit] {
                if dep.unit.mode.is_run_custom_build() {
                    let out_dir = self.files().out_dir(&dep.unit);
                    let script_meta = self.get_run_build_script_metadata(&dep.unit);
                    self.compilation
                        .extra_env
                        .entry(script_meta)
                        .or_insert_with(Vec::new)
                        .push(("OUT_DIR".to_string(), out_dir.display().to_string()));
                }
            }
        }

        self.collect_doc_merge_info()?;

        // Collect the result of the build into `self.compilation`.
        for unit in &self.bcx.roots {
            self.collect_tests_and_executables(unit)?;

            // Collect information for `rustdoc --test`.
            if unit.mode.is_doc_test() {
                let mut unstable_opts = false;
                let mut args = compiler::extern_args(self, unit, &mut unstable_opts)?;
                args.extend(compiler::lib_search_paths(self, unit)?);
                args.extend(compiler::lto_args(self, unit));
                args.extend(compiler::features_args(unit));
                args.extend(compiler::check_cfg_args(unit));

                let script_metas = self.find_build_script_metadatas(unit);
                if let Some(meta_vec) = script_metas.clone() {
                    for meta in meta_vec {
                        if let Some(output) = self.build_script_outputs.lock().unwrap().get(meta) {
                            for cfg in &output.cfgs {
                                args.push("--cfg".into());
                                args.push(cfg.into());
                            }

                            for check_cfg in &output.check_cfgs {
                                args.push("--check-cfg".into());
                                args.push(check_cfg.into());
                            }

                            for (lt, arg) in &output.linker_args {
                                if lt.applies_to(&unit.target, unit.mode) {
                                    args.push("-C".into());
                                    args.push(format!("link-arg={}", arg).into());
                                }
                            }
                        }
                    }
                }
                args.extend(unit.rustdocflags.iter().map(Into::into));

                use super::MessageFormat;
                let format = match self.bcx.build_config.message_format {
                    MessageFormat::Short => "short",
                    MessageFormat::Human => "human",
                    MessageFormat::Json { .. } => "json",
                };
                args.push("--error-format".into());
                args.push(format.into());

                self.compilation.to_doc_test.push(compilation::Doctest {
                    unit: unit.clone(),
                    args,
                    unstable_opts,
                    linker: self
                        .compilation
                        .target_linker(unit.kind)
                        .map(|p| p.to_path_buf()),
                    script_metas,
                    env: artifact::get_env(self, unit, self.unit_deps(unit))?,
                });
            }

            super::output_depinfo(self, unit)?;
        }

        for (script_meta, output) in self.build_script_outputs.lock().unwrap().iter() {
            self.compilation
                .extra_env
                .entry(*script_meta)
                .or_insert_with(Vec::new)
                .extend(output.env.iter().cloned());

            for dir in output.library_paths.iter() {
                self.compilation
                    .native_dirs
                    .insert(dir.clone().into_path_buf());
            }
        }
        Ok(())
    }

    fn guard_budget(&self, keys: usize) -> GuardBudget {
        GuardBudget::for_layouts(keys, self.files().layouts())
    }

    fn require_exclusive(&self, reason_for_retry: &RetryReason) -> CargoResult<()> {
        for layout in self.files().layouts() {
            let dir = layout.build_dir();
            let reason = match dir.access() {
                BuildDirAccess::Exclusive { .. } => continue,
                BuildDirAccess::Shared { .. } => "shared access",
                BuildDirAccess::Skipped { skipped } => skipped.description(),
            };
            let path = dir.build().parent().unwrap().join(".cargo-build-lock");
            anyhow::bail!(
                "cannot retry after {}: exclusive access to `{}` unavailable ({reason})",
                reason_for_retry,
                path.display()
            );
        }
        Ok(())
    }

    fn retry(self, reason: RetryReason) -> BuildAttemptOutcome<'a, 'gctx> {
        BuildAttemptOutcome::RetryExclusively {
            recovery: self.locks.recovery(reason),
            collisions: self.collisions,
            jobserver: self.jobserver,
            fingerprint_log: self.fingerprint_log,
        }
    }

    fn collect_tests_and_executables(&mut self, unit: &Unit) -> CargoResult<()> {
        let outputs = self.outputs(unit)?;
        let Some(kind) = CollectedOutput::for_unit(unit) else {
            return Ok(());
        };
        for output in outputs.iter() {
            if matches!(
                output.flavor,
                FileFlavor::DebugInfo
                    | FileFlavor::Auxiliary
                    | FileFlavor::Sbom
                    | FileFlavor::Unremap
            ) {
                continue;
            }

            match kind {
                CollectedOutput::Test => self
                    .compilation
                    .tests
                    .push(self.unit_output(unit, &output.path)?),
                CollectedOutput::Binary => self
                    .compilation
                    .binaries
                    .push(self.unit_output(unit, output.bin_dst())?),
                CollectedOutput::Cdylib => {
                    if !self.compilation.cdylibs.iter().any(|uo| uo.unit == *unit) {
                        self.compilation
                            .cdylibs
                            .push(self.unit_output(unit, output.bin_dst())?);
                    }
                }
            }
        }
        Ok(())
    }

    fn collect_doc_merge_info(&mut self) -> CargoResult<()> {
        if !self.bcx.gctx.cli_unstable().rustdoc_mergeable_info {
            return Ok(());
        }

        if !self.bcx.build_config.intent.is_doc() {
            return Ok(());
        }

        if self.bcx.build_config.intent.wants_doc_json_output() {
            // rustdoc JSON output doesn't support merge (yet?)
            return Ok(());
        }

        let mut doc_parts_map: HashMap<_, Vec<_>> = HashMap::default();

        let unit_iter = if self.bcx.build_config.intent.wants_deps_docs() {
            itertools::Either::Left(self.bcx.unit_graph.keys())
        } else {
            itertools::Either::Right(self.bcx.roots.iter())
        };

        for unit in unit_iter {
            if !unit.mode.is_doc() {
                continue;
            }
            // Assumption: one `rustdoc` call generates only one cross-crate info JSON.
            let outputs = self.outputs(unit)?;

            let Some(doc_parts) = outputs
                .iter()
                .find(|o| matches!(o.flavor, FileFlavor::DocParts))
            else {
                continue;
            };

            doc_parts_map
                .entry(unit.kind)
                .or_default()
                .push(doc_parts.path.to_owned());
        }

        self.compilation.rustdoc_fingerprints = Some(
            doc_parts_map
                .into_iter()
                .map(|(kind, doc_parts)| (kind, RustdocFingerprint::new(self, kind, doc_parts)))
                .collect(),
        );

        Ok(())
    }

    /// Returns the executable for the specified unit (if any).
    pub fn get_executable(&mut self, unit: &Unit) -> CargoResult<Option<PathBuf>> {
        let is_binary = unit.target.is_executable();
        let is_test = unit.mode.is_any_test();
        if !unit.mode.generates_executable() || !(is_binary || is_test) {
            return Ok(None);
        }
        Ok(self
            .outputs(unit)?
            .iter()
            .find(|o| o.flavor == FileFlavor::Normal)
            .map(|output| output.bin_dst().clone()))
    }

    #[tracing::instrument(skip_all)]
    pub fn prepare_units(&mut self) -> CargoResult<()> {
        let dest = self.bcx.profiles.get_dir_name();
        // A check only writes to the artifact directory for a timing report.
        let artifact_dir_use = match self.bcx.build_config.intent {
            UserIntent::Check { .. } if !self.bcx.build_config.timing_report => {
                ArtifactDirUse::Unused
            }
            UserIntent::Check { .. }
            | UserIntent::Build
            | UserIntent::Test
            | UserIntent::Doc { .. }
            | UserIntent::Doctest
            | UserIntent::Bench => ArtifactDirUse::Exclusive,
        };
        let host_layout = Layout::new(
            self.bcx.ws,
            None,
            &dest,
            artifact_dir_use,
            self.build_dir_use,
        )?;
        let mut targets = HashMap::default();
        for kind in self.bcx.all_kinds.iter() {
            if let CompileKind::Target(target) = *kind {
                let layout = Layout::new(
                    self.bcx.ws,
                    Some(target),
                    &dest,
                    artifact_dir_use,
                    self.build_dir_use,
                )?;
                targets.insert(target, layout);
            }
        }
        self.primary_packages
            .extend(self.bcx.roots.iter().map(|u| u.pkg.package_id()));
        self.compilation
            .root_crate_names
            .extend(self.bcx.roots.iter().map(|u| u.target.crate_name()));

        self.record_units_requiring_metadata();

        let files = CompilationFiles::new(self, host_layout, targets)?;
        self.files = Some(files);
        Ok(())
    }

    /// A busy planning probe leaves all setup and inspection to admission.
    pub(super) fn is_busy(&self, unit: &Unit) -> bool {
        // Avoid the index lookup on the directory-locked path.
        self.locks.keys().is_some() && self.locks.is_busy(self.bcx.unit_to_index[unit])
    }

    /// Prepare this context, ensuring that all filesystem directories are in
    /// place.
    #[tracing::instrument(skip_all)]
    pub fn prepare(&mut self) -> CargoResult<()> {
        self.files
            .as_mut()
            .unwrap()
            .host
            .prepare()
            .context("couldn't prepare build directories")?;
        for target in self.files.as_mut().unwrap().target.values_mut() {
            target
                .prepare()
                .context("couldn't prepare build directories")?;
        }

        let files = self.files.as_ref().unwrap();
        for &kind in self.bcx.all_kinds.iter() {
            let layout = files.layout(kind);
            if let Some(artifact_dir) = layout.artifact_dir() {
                self.compilation
                    .root_output
                    .insert(kind, artifact_dir.dest().to_path_buf());
            }
            for (unit, _) in self.bcx.unit_graph.iter() {
                if kind != unit.kind {
                    continue;
                }
                let out_dir = self.files().out_dir(unit);
                // An external writer may be replacing this directory. Leave
                // setup to admission when planning could not take a reader.
                if !self.is_busy(unit) {
                    paths::create_dir_all(&out_dir)?;
                }
                if unit.target.is_dylib() {
                    self.compilation
                        .dylibs_path
                        .entry(kind)
                        .or_default()
                        .insert(out_dir);
                }
            }
        }
        Ok(())
    }

    pub fn files(&self) -> &CompilationFiles<'a, 'gctx> {
        self.files.as_ref().unwrap()
    }

    /// Returns the filenames that the given unit will generate.
    pub fn outputs(&self, unit: &Unit) -> CargoResult<Arc<Vec<OutputFile>>> {
        self.files.as_ref().unwrap().outputs(unit, self.bcx)
    }

    /// The scheduler and fingerprint must omit exactly the same edges.
    pub(super) fn scheduled_deps(&self, unit: &Unit) -> &[UnitDep] {
        if unit.mode.is_run_custom_build() && self.planned_scripts.contains_key(unit) {
            return &[];
        }
        self.unit_deps(unit)
    }

    /// All resolved dependencies, including the implementation of a cached generator.
    pub fn unit_deps(&self, unit: &Unit) -> &[UnitDep] {
        &self.bcx.unit_graph[unit]
    }

    /// Returns the `RunCustomBuild` Units associated with the given Unit.
    ///
    /// If the package does not have a build script, this returns None.
    pub fn find_build_script_units(&self, unit: &Unit) -> Option<Vec<Unit>> {
        if unit.mode.is_run_custom_build() {
            return Some(vec![unit.clone()]);
        }

        let build_script_units: Vec<Unit> = self.bcx.unit_graph[unit]
            .iter()
            .filter(|unit_dep| {
                unit_dep.unit.mode.is_run_custom_build()
                    && unit_dep.unit.pkg.package_id() == unit.pkg.package_id()
            })
            .map(|unit_dep| unit_dep.unit.clone())
            .collect();
        if build_script_units.is_empty() {
            None
        } else {
            Some(build_script_units)
        }
    }

    /// Returns the metadata hash for the `RunCustomBuild` Unit associated with
    /// the given unit.
    ///
    /// If the package does not have a build script, this returns None.
    pub fn find_build_script_metadatas(&self, unit: &Unit) -> Option<Vec<UnitHash>> {
        self.find_build_script_units(unit).map(|units| {
            units
                .iter()
                .map(|u| self.get_run_build_script_metadata(u))
                .collect()
        })
    }

    /// Returns the metadata hash for a `RunCustomBuild` unit.
    pub fn get_run_build_script_metadata(&self, unit: &Unit) -> UnitHash {
        assert!(unit.mode.is_run_custom_build());
        self.files().metadata(unit).unit_id()
    }

    /// Returns the list of SBOM output file paths for a given [`Unit`].
    pub fn sbom_output_files(&self, unit: &Unit) -> CargoResult<Vec<PathBuf>> {
        Ok(self
            .outputs(unit)?
            .iter()
            .filter(|o| o.flavor == FileFlavor::Sbom)
            .map(|o| o.path.clone())
            .collect())
    }

    /// Returns the list of unremap file paths for a given [`Unit`].
    pub fn unremap_output_files(&self, unit: &Unit) -> CargoResult<Vec<PathBuf>> {
        Ok(self
            .outputs(unit)?
            .iter()
            .filter(|o| o.flavor == FileFlavor::Unremap)
            .map(|o| o.path.clone())
            .collect())
    }

    pub fn is_primary_package(&self, unit: &Unit) -> bool {
        self.primary_packages.contains(&unit.pkg.package_id())
    }

    /// Returns a [`UnitOutput`] which represents some information about the
    /// output of a unit.
    pub fn unit_output(&self, unit: &Unit, path: &Path) -> CargoResult<UnitOutput> {
        let script_metas = self.find_build_script_metadatas(unit);
        let env = artifact::get_env(&self, unit, self.unit_deps(unit))?;
        Ok(UnitOutput {
            unit: unit.clone(),
            path: path.to_path_buf(),
            script_metas,
            env,
        })
    }

    /// Check if any output file name collision happens.
    /// See <https://github.com/rust-lang/cargo/issues/6313> for more.
    #[tracing::instrument(skip_all)]
    fn check_collisions(&mut self) -> CargoResult<()> {
        let mut collisions = HashMap::<Unit, HashSet<PathBuf>>::default();
        let mut record = |unit: &Unit, other: &Unit, path: &Path| {
            for writer in [unit, other] {
                collisions
                    .entry(writer.clone())
                    .or_default()
                    .insert(path.to_owned());
            }
        };
        let mut output_collisions = HashMap::default();
        let describe_collision = |unit: &Unit, other_unit: &Unit| -> String {
            format!(
                "the {} target `{}` in package `{}` has the same output filename as the {} target `{}` in package `{}`",
                unit.target.kind().description(),
                unit.target.name(),
                unit.pkg.package_id(),
                other_unit.target.kind().description(),
                other_unit.target.name(),
                other_unit.pkg.package_id(),
            )
        };
        let suggestion = [
            Level::NOTE.message("this may become a hard error in the future; see <https://github.com/rust-lang/cargo/issues/6313>"),
            Level::HELP.message("consider changing their names to be unique or compiling them separately")
        ];
        let rustdoc_suggestion = [
            Level::NOTE.message("this is a known bug where multiple crates with the same name use the same path; see <https://github.com/rust-lang/cargo/issues/6313>")
        ];
        let report_collision = |unit: &Unit,
                                other_unit: &Unit,
                                path: &PathBuf,
                                messages: &[Message<'_>]|
         -> CargoResult<()> {
            if unit.target.name() == other_unit.target.name() {
                self.bcx.gctx.shell().print_report(
                    &[Level::WARNING
                        .secondary_title(format!("output filename collision at {}", path.display()))
                        .elements(
                            [Level::NOTE.message(describe_collision(unit, other_unit))]
                                .into_iter()
                                .chain(messages.iter().cloned()),
                        )],
                    false,
                )
            } else {
                self.bcx.gctx.shell().print_report(
                    &[Level::WARNING
                        .secondary_title(format!("output filename collision at {}", path.display()))
                        .elements([
                            Level::NOTE.message(describe_collision(unit, other_unit)),
                            Level::NOTE.message("if this looks unexpected, it may be a bug in Cargo. Please file a bug \
                                report at https://github.com/rust-lang/cargo/issues/ with as much information as you \
                                can provide."),
                            Level::NOTE.message(format!("cargo {} running on `{}` target `{}`",
                                crate::version(), self.bcx.host_triple(), self.bcx.target_data.short_name(&unit.kind))),
                            Level::NOTE.message(format!("first unit: {unit:?}")),
                            Level::NOTE.message(format!("second unit: {other_unit:?}")),
                        ])],
                    false,
                )
            }
        };

        fn doc_collision_error(unit: &Unit, other_unit: &Unit) -> CargoResult<()> {
            bail!(
                "document output filename collision\n\
                 The {} `{}` in package `{}` has the same name as the {} `{}` in package `{}`.\n\
                 Only one may be documented at once since they output to the same path.\n\
                 Consider documenting only one, renaming one, \
                 or marking one with `doc = false` in Cargo.toml.",
                unit.target.kind().description(),
                unit.target.name(),
                unit.pkg,
                other_unit.target.kind().description(),
                other_unit.target.name(),
                other_unit.pkg,
            );
        }

        let mut keys = self
            .bcx
            .unit_graph
            .keys()
            .filter(|unit| !unit.mode.is_run_custom_build())
            .collect::<Vec<_>>();
        // Sort for consistent error messages.
        keys.sort_unstable();
        // These are kept separate to retain compatibility with older
        // versions, which generated an error when there was a duplicate lib
        // or bin (but the old code did not check bin<->lib collisions). To
        // retain backwards compatibility, this only generates an error for
        // duplicate libs or duplicate bins (but not both). Ideally this
        // shouldn't be here, but since there isn't a complete workaround,
        // yet, this retains the old behavior.
        let mut doc_libs = HashMap::default();
        let mut doc_bins = HashMap::default();
        for unit in keys {
            if unit.mode.is_doc() && self.is_primary_package(unit) {
                // These situations have been an error since before 1.0, so it
                // is not a warning like the other situations.
                if unit.target.is_lib() {
                    if let Some(prev) = doc_libs.insert((unit.target.crate_name(), unit.kind), unit)
                    {
                        doc_collision_error(unit, prev)?;
                    }
                } else if let Some(prev) =
                    doc_bins.insert((unit.target.crate_name(), unit.kind), unit)
                {
                    doc_collision_error(unit, prev)?;
                }
            }
            for output in self.outputs(unit)?.iter() {
                if let Some(other_unit) = output_collisions.insert(output.path.clone(), unit) {
                    record(unit, other_unit, &output.path);
                    if unit.mode.is_doc() {
                        // See https://github.com/rust-lang/rust/issues/56169
                        // and https://github.com/rust-lang/rust/issues/61378
                        report_collision(unit, other_unit, &output.path, &rustdoc_suggestion)?;
                    } else {
                        report_collision(unit, other_unit, &output.path, &suggestion)?;
                    }
                }
                if let Some(hardlink) = output.hardlink.as_ref() {
                    if let Some(other_unit) = output_collisions.insert(hardlink.clone(), unit) {
                        record(unit, other_unit, hardlink);
                        report_collision(unit, other_unit, hardlink, &suggestion)?;
                    }
                }
                if let Some(ref export_path) = output.export_path {
                    if let Some(other_unit) = output_collisions.insert(export_path.clone(), unit) {
                        record(unit, other_unit, export_path);
                        self.bcx.gctx.shell().print_report(
                            &[Level::WARNING
                                .secondary_title(format!(
                                    "`--artifact-dir` filename collision at {}",
                                    export_path.display()
                                ))
                                .elements(
                                    [Level::NOTE.message(describe_collision(unit, other_unit))]
                                        .into_iter()
                                        .chain(suggestion.iter().cloned()),
                                )],
                            false,
                        )?;
                    }
                }
            }
        }
        self.collisions = collisions;
        Ok(())
    }

    /// Records the list of units which are required to emit metadata.
    ///
    /// Units which depend only on the metadata of others requires the others to
    /// actually produce metadata, so we'll record that here.
    fn record_units_requiring_metadata(&mut self) {
        for (key, deps) in self.bcx.unit_graph.iter() {
            for dep in deps {
                if self.only_requires_rmeta(key, &dep.unit) {
                    self.rmeta_required.insert(dep.unit.clone());
                }
            }
        }
    }

    /// Returns whether when `parent` depends on `dep` if it only requires the
    /// metadata file from `dep`.
    pub fn only_requires_rmeta(&self, parent: &Unit, dep: &Unit) -> bool {
        // We're only a candidate for requiring an `rmeta` file if we
        // ourselves are building an rlib,
        !parent.requires_upstream_objects()
            && parent.mode == CompileMode::Build
            // Our dependency must also be built as an rlib, otherwise the
            // object code must be useful in some fashion
            && !dep.requires_upstream_objects()
            && dep.mode == CompileMode::Build
    }

    /// Is rustc given only this producer's metadata for the dependency?
    pub(crate) fn uses_metadata(&self, parent: &Unit, dep: &Unit) -> bool {
        self.only_requires_rmeta(parent, dep) || dep.mode.is_check()
    }

    /// Returns whether when `unit` is built whether it should emit metadata as
    /// well because some compilations rely on that.
    pub fn rmeta_required(&self, unit: &Unit) -> bool {
        self.rmeta_required.contains(unit)
    }

    /// Finds metadata for Doc/Docscrape units.
    ///
    /// rustdoc needs a -Cmetadata flag in order to recognize StableCrateIds that refer to
    /// items in the crate being documented. The -Cmetadata flag used by reverse-dependencies
    /// will be the metadata of the Cargo unit that generated the current library's rmeta file,
    /// which should be a Check unit.
    ///
    /// If the current crate has reverse-dependencies, such a Check unit should exist, and so
    /// we use that crate's metadata. If not, we use the crate's Doc unit so at least examples
    /// scraped from the current crate can be used when documenting the current crate.
    #[tracing::instrument(skip_all)]
    pub fn compute_metadata_for_doc_units(&mut self) {
        for unit in self.bcx.unit_graph.keys() {
            if !unit.mode.is_doc() && !unit.mode.is_doc_scrape() {
                continue;
            }

            let matching_units = self
                .bcx
                .unit_graph
                .keys()
                .filter(|other| {
                    unit.pkg == other.pkg
                        && unit.target == other.target
                        && !other.mode.is_doc_scrape()
                })
                .collect::<Vec<_>>();
            let metadata_unit = matching_units
                .iter()
                .find(|other| other.mode.is_check())
                .or_else(|| matching_units.iter().find(|other| other.mode.is_doc()))
                .unwrap_or(&unit);
            self.metadata_for_doc_units
                .insert(unit.clone(), self.files().metadata(metadata_unit));
        }
    }
}
