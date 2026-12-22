//! Input identities for rustc invocations. The index key is deliberately
//! computable without constructing a command. Only the full request and the
//! predicates from the compiler's dep-info can authorize reuse.

mod components;
mod dependencies;
mod environment;
#[cfg(target_os = "linux")]
mod file_identity;
pub(crate) mod lease;
pub(crate) mod macros;
#[cfg(target_os = "linux")]
mod memo;
mod native;
mod options;
mod pipeline;
mod prefetch;
pub(crate) mod report;
pub(crate) mod script;
mod sharing;
mod stage;
mod toolchain;
pub(crate) mod verify;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::compiler::{BuildScriptOutputs, BuildScripts, DiagnosticWidth};
use cargo_util::collections::HashSet;
use cargo_util::{Observation, ProcessBuilder, paths};
use cargo_util_schemas::core::CrateType;
use cargo_util_schemas::manifest::TomlTrimPaths;
use serde::{Deserialize, Serialize};

use self::report::{Miss, PublicationStatus};
use super::keys::{ContentHash, InputDigest, LookupKey, RootedPath};
use super::store::{Candidate, CandidateEnv, CandidateFile, LoadedManifest, Store, StoredFile};
use super::tier::Persistence;
use crate::compiler::{BuildRunner, CompileMode, Unit, UnitIndex, fingerprint};
use crate::config::Env;
use crate::workspace::{BuildCacheSharing, PackageId};
use crate::{CargoResult, GlobalContext};

/// Count decisions only when the worker installs a result or commits to
/// running the command. Speculative lookups and lease probes do neither.
#[derive(Default)]
pub(crate) struct Outcomes {
    hits: AtomicUsize,
    misses: AtomicUsize,
}

/// Correlate speculative I/O with command admission without exposing command
/// arguments, paths or environment values. One lookup can serve several jobs.
pub(crate) struct Admission<'a> {
    key: LookupKey,
    outcomes: &'a Outcomes,
}

impl Admission<'_> {
    pub(crate) fn hit(self, report: Option<&report::Measurement>) {
        if let Some(report) = report {
            report.decide(report::Decision::Installed);
        }
        self.outcomes.hits.fetch_add(1, Ordering::Relaxed);
        tracing::trace!(key = %self.key, "build cache installed");
    }

    pub(crate) fn miss(self, report: Option<&report::Measurement>, reason: report::Miss) {
        if let Some(report) = report {
            report.decide(report::Decision::Miss(reason));
        }
        self.outcomes.misses.fetch_add(1, Ordering::Relaxed);
        tracing::trace!(key = %self.key, "build cache executing");
    }
}

pub(crate) struct UnitCache {
    report: Option<Arc<report::Report>>,
    host_link_id: Option<String>,
    generated_packages: super::tier::GeneratedPackages,
    compilations: Outcomes,
    scripts: Outcomes,
    persistence: Option<Persistence>,
    publication_wait: Option<std::time::Duration>,
    lookups: OnceLock<BTreeMap<UnitIndex, LookupKey>>,
    store: Arc<Store>,
    toolchains: toolchain::Toolchains,
    /// Metadata readiness does not imply that all objects have been published.
    admission: std::sync::RwLock<pipeline::Attempt>,
    pipeline: Mutex<pipeline::Pipeline>,
    artifacts: dependencies::Artifacts,
    mentions: environment::Mentions,
    /// The variables that a compiler inherits from Cargo.
    inherited: Arc<Env>,
    verification: Option<verify::Verification>,
}

impl Drop for UnitCache {
    fn drop(&mut self) {
        tracing::debug!(
            compiler_hits = self.compilations.hits.load(Ordering::Relaxed),
            compiler_misses = self.compilations.misses.load(Ordering::Relaxed),
            script_hits = self.scripts.hits.load(Ordering::Relaxed),
            script_misses = self.scripts.misses.load(Ordering::Relaxed),
            "build cache summary"
        );
    }
}

impl UnitCache {
    pub(crate) fn new(gctx: &GlobalContext) -> CargoResult<Option<Self>> {
        let publication_wait = super::tier::publication_wait(gctx)?;
        let Some(store) = gctx.shared_store().cloned() else {
            anyhow::ensure!(
                publication_wait.is_none(),
                "build cache unavailable for publication"
            );
            return Ok(None);
        };
        Ok(Some(Self {
            report: report::Report::enabled(),
            host_link_id: super::tier::host_link_id(gctx)?,
            generated_packages: super::tier::generated_packages(gctx)?,
            compilations: Outcomes::default(),
            scripts: Outcomes::default(),
            lookups: OnceLock::new(),
            publication_wait,
            persistence: Persistence::start(gctx, store.clone())?,
            store,
            toolchains: toolchain::Toolchains::default(),
            admission: Default::default(),
            pipeline: Mutex::default(),
            artifacts: dependencies::Artifacts::default(),
            mentions: environment::Mentions::default(),
            inherited: gctx.env_snapshot(),
            verification: verify::Verification::new(gctx)?,
        }))
    }

    /// Report the comparisons of a build, including one that failed.
    pub(crate) fn report_verification(&self, gctx: &GlobalContext) -> CargoResult<()> {
        match &self.verification {
            Some(verification) => verification.summarize(gctx),
            None => Ok(()),
        }
    }

    pub(crate) fn finish(&self, gctx: &GlobalContext) -> CargoResult<()> {
        if let Some(wait) = self.publication_wait {
            let tier = self.persistence.as_ref().ok_or_else(|| {
                anyhow::anyhow!("storage.build-cache-wait requires an enabled storage destination")
            })?;
            gctx.with_publication_budget(wait, |remaining| {
                let started = std::time::Instant::now();
                if let Some(source) = gctx.active_source_cache() {
                    source.schedule(remaining);
                }
                tier.finish(remaining.saturating_sub(started.elapsed()))
            })?;
        }
        Ok(())
    }

    fn generated_root(&self, runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<GeneratedRoot> {
        // A program only gets here for a check, which doesn't link it.
        if !(unit.target.is_lib() || unit.target.is_bin())
            || unit.mode.is_rustc_test()
            || !matches!(unit.profile.trim_paths, TomlTrimPaths::All)
        {
            return None;
        }
        let mut scripts = runner
            .unit_deps(unit)
            .iter()
            .map(|edge| &edge.unit)
            .filter(|dep| dep.mode.is_run_custom_build() && dep.pkg == unit.pkg);
        let path = runner.files().out_dir(scripts.next()?);
        if scripts.next().is_some() {
            return None;
        }
        let name = unit.pkg.name().to_string();
        if unit.pkg.package_id().source_id().is_registry() {
            Some(GeneratedRoot::Registry {
                path,
                name,
                checksum: unit.pkg.summary().checksum()?.to_owned(),
            })
        } else if unit.pkg.package_id().source_id().is_path()
            && !unit.target.proc_macro()
            && self.generated_packages.local.contains(&name)
        {
            Some(GeneratedRoot::Local(path))
        } else {
            None
        }
    }

    pub(crate) fn completed(&self, index: UnitIndex) {
        let first = self.complete_producer(index);
        if first
            && let Some(tier) = &self.persistence
            && let Some(&key) = self.lookups.get().and_then(|keys| keys.get(&index))
        {
            tier.completed(key);
        }
    }

    pub(crate) fn reset_attempt(&self) {
        if let Some(tier) = &self.persistence {
            tier.cancel_prefetch();
        }
        *self.pipeline.lock().unwrap() = pipeline::Pipeline::default();
        *self.admission.write().unwrap() = pipeline::Attempt::Active;
        self.artifacts.clear();
    }

    pub(crate) fn has_provider(&self) -> bool {
        self.persistence.is_some()
    }

    pub(crate) fn reading(&self, index: UnitIndex) -> bool {
        self.persistence.as_ref().is_some_and(|tier| {
            self.lookups
                .get()
                .and_then(|keys| keys.get(&index))
                .is_some_and(|&key| tier.reading(key))
        })
    }

    pub(crate) fn runnable(&self, index: UnitIndex, priority: usize, mode: CompileMode) {
        if let Some(tier) = &self.persistence
            && let Some(key) = self.lookups.get().and_then(|keys| keys.get(&index))
        {
            // Favor units on long dependency paths. Within a path, a
            // code-generating invocation typically costs more than a check.
            let cost = priority
                .saturating_mul(2)
                .saturating_add(if mode.is_check() { 1 } else { 2 });
            tier.prioritize(*key, cost);
        }
    }

    pub(crate) fn prefetch(
        &self,
        runner: &BuildRunner<'_, '_>,
        units: &[Unit],
        priority: impl Fn(&Unit) -> usize,
    ) {
        if let Some(tier) = &self.persistence {
            // Inspection visits consumers first. A limited prefetch budget
            // is more useful to commands that can start immediately. Use
            // stable discovery order for equally expensive ready units.
            let dirty: HashSet<_> = units.iter().collect();
            let (mut ready, mut waiting): (Vec<_>, Vec<_>) = units.iter().partition(|unit| {
                runner
                    .unit_deps(unit)
                    .iter()
                    .all(|dep| !dirty.contains(&dep.unit))
            });
            for group in [&mut ready, &mut waiting] {
                group.sort_by_cached_key(|unit| {
                    // Code generation and linking are more expensive than
                    // metadata alone. Break dependency-cost ties only.
                    let work = if unit.mode.is_check() {
                        0
                    } else if unit.target.proc_macro() || unit.target.is_custom_build() {
                        2
                    } else {
                        1
                    };
                    std::cmp::Reverse((priority(unit), work))
                });
            }
            let mut lookups = BTreeMap::new();
            let mut hints = BTreeMap::new();
            let mut keys = Vec::new();
            for unit in ready.into_iter().chain(waiting) {
                let key = if let Ok(lookup) = lookup(runner, unit) {
                    if let Some(hint) = prefetch::Source::new(unit) {
                        hints.insert(lookup.key, hint);
                    }
                    lookup.key
                } else if let Some(recipe) = script::Recipe::prepare(runner, unit) {
                    recipe.lookup_key()
                } else {
                    continue;
                };
                lookups.insert(runner.bcx.unit_to_index[unit], key);
                tracing::trace!(target = %unit.target.name(), %key, "build cache lookup");
                keys.push(key);
            }
            let jobs = runner.bcx.build_config.jobs;
            // Apply the same user overrides as command preparation. A build
            // script could supply its own values, so leave those graphs to
            // the final command check. Windows names are case insensitive.
            let inherited = runner.bcx.gctx.env_snapshot();
            let overrides = runner.bcx.gctx.env_config().ok().cloned().filter(|values| {
                (!cfg!(windows) || values.is_empty())
                    && !runner
                        .bcx
                        .unit_graph
                        .keys()
                        .any(|unit| unit.mode.is_run_custom_build())
            });
            tier.prefetch_matching(
                &self.store,
                keys.into_iter(),
                jobs,
                move |key, candidate| {
                    overrides.as_ref().is_none_or(|values| {
                        matches_inherited_env(candidate, |name| {
                            values
                                .get(name)
                                .map(|value| value.as_os_str())
                                .or_else(|| inherited.get_env_os(name))
                                .map(|value| ContentHash::of_bytes(value.as_encoded_bytes()))
                        })
                    }) && hints
                        .get(&key)
                        .is_none_or(|source| source.matches(&candidate.files))
                },
            );
            let _ = self.lookups.set(lookups);
        }
    }
}

/// The first rule that excludes a unit. Avoid logging the command,
/// source paths or inherited environment when explaining a bypass.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Bypass {
    CacheDisabled,
    AuxiliaryOutput,
    ScriptPolicy,
    RequestRejected,
    UnsupportedCommand,
    /// Records of older clients name the setting that this one replaces.
    #[serde(alias = "excluded-package")]
    SharingPolicy,
    ExecutableLinkInputs,
    TargetKind,
    Primary,
    Dependencies,
    NativeLinks,
    HostLinkIdentity,
    HostPlatform,
    HostOutputLayout,
    HostDependency,
    OutputLayout,
    Wrapper,
    CompilerOptions,
    Incremental,
    Fingerprinting,
    RegistryChecksum,
    GitRevision,
    SourceUrl,
    UntrimmedPaths,
    PackageLayout,
    SourceKind,
}

struct Lookup {
    key: LookupKey,
    product: Product,
    linker: options::LinkerSelection,
    excluded: Vec<PathBuf>,
}

/// A coarse lookup needs no source reads or dependency observations.
fn lookup(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Result<Lookup, Bypass> {
    if sharing::policy(runner, unit) == BuildCacheSharing::Local {
        return Err(Bypass::SharingPolicy);
    }
    let bcx = runner.bcx;
    let compiler = bcx.rustc();
    let id = unit.pkg.package_id();
    // Neither the rustc command nor dep-info describes the full link.
    // A tool digest cannot identify startup objects, linker scripts or
    // archives selected by native search paths, including those supplied
    // by dependencies. Keep application and test links on the normal path.
    if unit.mode == CompileMode::Test || (unit.mode == CompileMode::Build && unit.target.is_bin()) {
        return Err(Bypass::ExecutableLinkInputs);
    }
    let product = Product::classify(runner, unit)?;
    if unit.pkg.manifest().metabuild().is_some() || unit.artifact.is_true() || unit.is_std {
        return Err(Bypass::TargetKind);
    }
    // A mandatory root invocation or primary compiler override (such
    // as the fix proxy) can have effects beyond the compiler outputs.
    let primary = runner.is_primary_package(unit);
    let root = bcx.roots.contains(unit);
    if (primary && bcx.build_config.primary_unit_rustc.is_some())
        || (root && bcx.build_config.force_rebuild)
        || ((primary || root) && !bcx.ws.is_member(&unit.pkg))
    {
        return Err(Bypass::Primary);
    }
    // Host links have already validated every producer in classify.
    if !product.links_host_tool() && dependencies::producers(runner, unit).is_none() {
        return Err(Bypass::Dependencies);
    }
    // Cargo runs the workspace wrapper for members only. Clippy uses it, and
    // its dependencies are ordinary compilations.
    if compiler.wrapper.is_some()
        || (compiler.workspace_wrapper.is_some() && bcx.ws.is_member(&unit.pkg))
    {
        return Err(Bypass::Wrapper);
    }
    let linker = options::classify(unit).ok_or(Bypass::CompilerOptions)?;
    if unit.profile.codegen_backend.is_some() || bcx.extra_args_for(unit).is_some() {
        return Err(Bypass::CompilerOptions);
    }
    if bcx.gctx.cli_unstable().binary_dep_depinfo || bcx.gctx.cli_unstable().checksum_freshness {
        return Err(Bypass::Fingerprinting);
    }
    let mut excluded = Vec::new();
    let mut key = if id.source_id().is_registry() {
        super::source::identity(&id.source_id()).ok_or(Bypass::SourceUrl)?;
        let mut key = KeyHasher::new("cargo-registry-library-v2");
        key.str_field("package", &id.to_string());
        key.str_field("source", id.source_id().url().as_str());
        key.str_field(
            "checksum",
            unit.pkg
                .summary()
                .checksum()
                .ok_or(Bypass::RegistryChecksum)?,
        );
        key
    } else if id.source_id().is_git() && matches!(unit.profile.trim_paths, TomlTrimPaths::All) {
        // The checkout name and remapped paths use abbreviated object IDs.
        // Always key the full revision resolved for this package.
        let revision = id
            .source_id()
            .precise_git_fragment()
            .ok_or(Bypass::GitRevision)?;
        if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Bypass::GitRevision);
        }
        let source = id.source_id();
        let remote = super::source::identity(&source).ok_or(Bypass::SourceUrl)?;
        let mut key = KeyHasher::new("cargo-git-library-v1");
        key.str_field("source", remote);
        key.str_field("revision", revision);
        key.str_field("name", &id.name());
        key.str_field("version", &id.version().to_string());
        key
    } else if id.source_id().is_path() {
        // With object-only trimming rustc can retain absolute paths in
        // metadata and debug sections. Bind both the package and the
        // working directory even if the source argument is relative.
        match unit.profile.trim_paths {
            TomlTrimPaths::All => {}
            TomlTrimPaths::Object => {}
            _ => return Err(Bypass::UntrimmedPaths),
        }
        let root = unit.pkg.root();
        let member = root.strip_prefix(bcx.ws.root()).ok();
        // Only omit actual output directories, never a common ancestor.
        // A compiler read below one cannot be published because dep-info
        // must resolve every file to a digest in the package snapshot.
        for path in [bcx.ws.build_dir(), bcx.ws.target_dir()] {
            let path = path.into_path_unlocked();
            if path.starts_with(root) {
                if product.links_host_tool() || path.parent() != Some(root) {
                    return Err(Bypass::PackageLayout);
                }
                excluded.push(path);
            }
        }
        let mut key = if member.is_some() {
            KeyHasher::new("cargo-workspace-library-v1")
        } else {
            // Another workspace can build the package in its own directory.
            for path in cache_directories(root).ok_or(Bypass::PackageLayout)? {
                if product.links_host_tool() {
                    return Err(Bypass::PackageLayout);
                }
                if !excluded.contains(&path) {
                    excluded.push(path);
                }
            }
            KeyHasher::new("cargo-path-library-v1")
        };
        key.str_field("name", &id.name());
        key.str_field("version", &id.version().to_string());
        // Cargo identifies a package outside by its name and version alone.
        if let Some(relative) = member {
            key.field("package", relative.as_os_str().as_encoded_bytes());
        }
        for path in &excluded {
            key.field("excluded", path.file_name().unwrap().as_encoded_bytes());
        }
        key
    } else {
        return Err(Bypass::SourceKind);
    };
    if product.links_host_tool() {
        let id = runner
            .unit_cache
            .as_ref()
            .and_then(|cache| cache.host_link_id.as_deref())
            .ok_or(Bypass::HostLinkIdentity)?;
        key.str_field("host-link-id", id);
    }
    match product {
        Product::Library | Product::Metadata => {}
        Product::BuildScript => key.str_field("product", "build-script"),
        Product::ProcMacro => key.str_field("product", "proc-macro"),
    }
    key.str_field("version", &compiler.verbose_version);
    key.str_field("unit", &runner.files().metadata(unit).unit_id().to_string());
    Ok(Lookup {
        key: key.finish_key(),
        product,
        linker,
        excluded,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Product {
    Library,
    Metadata,
    BuildScript,
    ProcMacro,
}

impl Product {
    fn links_host_tool(self) -> bool {
        matches!(self, Self::BuildScript | Self::ProcMacro)
    }

    fn classify(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Result<Self, Bypass> {
        // Check emits only metadata and dep-info, even for a test harness
        // or executable. The full request distinguishes --test and crate
        // type. Never admit a linked executable through this branch.
        if unit.mode.is_check()
            && !unit.target.is_custom_build()
            && matches!(
                unit.target.rustc_crate_types().as_slice(),
                [CrateType::Lib | CrateType::Rlib | CrateType::Bin]
            )
        {
            return Ok(Self::Metadata);
        }
        if unit.mode == CompileMode::Build
            && unit.target.is_lib()
            && matches!(
                unit.target.rustc_crate_types().as_slice(),
                [CrateType::Lib | CrateType::Rlib]
            )
        {
            return Ok(Self::Library);
        }
        let product = if unit.target.is_custom_build() {
            Self::BuildScript
        } else if unit.target.proc_macro()
            && matches!(
                unit.target.rustc_crate_types().as_slice(),
                [CrateType::ProcMacro]
            )
        {
            Self::ProcMacro
        } else {
            return Err(Bypass::TargetKind);
        };
        if unit.mode != CompileMode::Build
            || !unit.kind.is_host()
            || runner.bcx.rustc().host.as_str() != "x86_64-unknown-linux-gnu"
        {
            return Err(Bypass::HostPlatform);
        }
        // GNU DWARF is embedded by default. Split debug companions
        // and runtime paths require additional output and path checks.
        if unit.profile.rpath
            || unit
                .profile
                .split_debuginfo
                .is_some_and(|mode| mode.as_str() != "off")
        {
            return Err(Bypass::HostOutputLayout);
        }
        if !matches!(unit.profile.trim_paths, TomlTrimPaths::All) {
            return Err(Bypass::UntrimmedPaths);
        }
        // Reject native links and custom code generation throughout the graph.
        // Script directives and generated files are checked at request time.
        for dep in dependencies::producers(runner, unit).ok_or(Bypass::Dependencies)? {
            if (dep.mode != CompileMode::Build && !dep.mode.is_run_custom_build())
                || options::classify(dep).is_none()
                || dep.profile.codegen_backend.is_some()
                || dep
                    .profile
                    .split_debuginfo
                    .is_some_and(|mode| mode.as_str() != "off")
                || (dep.profile.debuginfo.is_turned_on()
                    && !matches!(dep.profile.trim_paths, TomlTrimPaths::All))
                || runner.bcx.extra_args_for(dep).is_some()
            {
                return Err(Bypass::HostDependency);
            }
        }
        Ok(product)
    }

    fn accepts(self, unit: &Unit, name: &Path) -> bool {
        match self {
            Self::Metadata => name.extension().is_some_and(|ext| ext == "rmeta"),
            Self::Library => matches!(
                name.extension().and_then(|ext| ext.to_str()),
                Some("rlib" | "rmeta")
            ),
            Self::ProcMacro => name.extension().is_some_and(|ext| ext == "so"),
            Self::BuildScript => name == Path::new(unit.target.crate_name().as_str()),
        }
    }
}

enum GeneratedRoot {
    Local(PathBuf),
    Registry {
        path: PathBuf,
        name: String,
        checksum: String,
    },
}

pub(crate) struct Recipe {
    unit: UnitIndex,
    mode: CompileMode,
    excluded: Vec<PathBuf>,
    product: Product,
    linker: options::LinkerSelection,
    cache: Arc<UnitCache>,
    key: LookupKey,
    package: PathBuf,
    /// The location of the package without links, which rustc can record.
    resolved_package: PathBuf,
    checkout: Option<PathBuf>,
    /// The workspace, or the package itself if it is outside.
    cwd: PathBuf,
    dependencies: dependencies::Inputs,
    /// The package's own script output, if the user permits relocation.
    generated_root: Option<GeneratedRoot>,
    /// Rustc's private incremental state never enters the cached outputs.
    incremental: Option<PathBuf>,
    source: PathBuf,
    build: PathBuf,
    output: PathBuf,
    outputs: BTreeSet<PathBuf>,
    sysroot: PathBuf,
    target_libdir: PathBuf,
    trim: TomlTrimPaths,
    messages: PathBuf,
    diagnostic_width: Option<DiagnosticWidth>,
}

impl Recipe {
    pub(crate) fn prepare(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Result<Self, Bypass> {
        let cache = runner.unit_cache.clone().ok_or_else(|| {
            if runner.bcx.gctx.cli_unstable().build_cache {
                Bypass::UnsupportedCommand
            } else {
                Bypass::CacheDisabled
            }
        })?;
        let lookup = lookup(runner, unit).and_then(|lookup| {
            Self::from_lookup(runner, unit, cache, lookup).ok_or(Bypass::OutputLayout)
        });
        match lookup {
            Ok(recipe) => {
                tracing::trace!(key = %recipe.key, package = %unit.pkg.name(), target = %unit.target.name(), mode = ?unit.mode, kind = ?unit.target.kind(), "build cache eligible");
                Ok(recipe)
            }
            Err(reason) => {
                tracing::trace!(?reason, package = %unit.pkg.name(), target = %unit.target.name(), mode = ?unit.mode, kind = ?unit.target.kind(), "build cache bypass");
                Err(reason)
            }
        }
    }

    fn from_lookup(
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        cache: Arc<UnitCache>,
        lookup: Lookup,
    ) -> Option<Self> {
        let Lookup {
            key,
            product,
            linker,
            excluded,
        } = lookup;
        let output = runner.files().output_dir(unit);
        let mut outputs = BTreeSet::new();
        for file in &*runner.outputs(unit).ok()? {
            // Cargo writes these independently from the current path mappings.
            if file.flavor == crate::compiler::FileFlavor::Unremap {
                continue;
            }
            // The target description lists a possible .dwp companion
            // even with split debuginfo disabled.
            if product.links_host_tool() && file.flavor == crate::compiler::FileFlavor::DebugInfo {
                continue;
            }
            let name = file.path.strip_prefix(&output).ok()?;
            if name.components().count() != 1 || !product.accepts(unit, name) {
                return None;
            }
            outputs.insert(name.to_owned());
        }
        if outputs.is_empty() {
            return None;
        }
        let (source, cwd) = crate::util::path_args(runner.bcx.ws, unit);
        let workspace = runner.bcx.ws.root();
        let base = if unit.pkg.root().starts_with(workspace) {
            workspace
        } else {
            unit.pkg.root()
        };
        if unit.is_local() && cwd != base {
            return None;
        }
        // A Git package may be nested below the checkout. Resolve
        // relative links against the repository, not the package root.
        let checkout = if unit.pkg.package_id().source_id().is_git() {
            let base = runner.bcx.gctx.git_checkouts_path().into_path_unlocked();
            let mut parts = unit.pkg.root().strip_prefix(&base).ok()?.iter();
            Some(base.join(parts.next()?).join(parts.next()?))
        } else {
            None
        };
        let generated_root = cache.generated_root(runner, unit);
        Some(Self {
            unit: runner.bcx.unit_to_index[unit],
            checkout,
            generated_root,
            incremental: unit
                .profile
                .incremental
                .then(|| runner.files().incremental_dir(unit).to_owned()),
            product,
            linker,
            excluded,
            mode: unit.mode,
            dependencies: dependencies::Inputs::prepare(runner, unit, product)?,
            cwd,
            cache,
            outputs,
            key,
            package: unit.pkg.root().to_owned(),
            resolved_package: unit.pkg.root().canonicalize().ok()?,
            source,
            build: runner.bcx.ws.build_dir().into_path_unlocked(),
            output,
            sysroot: runner.bcx.target_data.info(unit.kind).sysroot.clone(),
            target_libdir: runner
                .bcx
                .target_data
                .info(unit.kind)
                .sysroot_target_libdir
                .clone(),
            trim: unit.profile.trim_paths.clone(),
            diagnostic_width: None,
            messages: runner.files().message_cache_path(unit),
        })
    }

    /// Cover the search paths that build scripts add to the command.
    pub(crate) fn add_search_paths(
        &mut self,
        package: PackageId,
        build_scripts: &BuildScripts,
        outputs: &BuildScriptOutputs,
    ) -> Result<(), Bypass> {
        for (producer, metadata) in &build_scripts.to_link {
            let output = outputs.get(*metadata).ok_or(Bypass::NativeLinks)?;
            for path in &output.library_paths {
                // The package itself also selects the libraries to link.
                if *producer == package {
                    return Err(Bypass::NativeLinks);
                }
                (self.dependencies.native).insert(path, self.product, &self.build)?;
            }
        }
        Ok(())
    }

    pub(crate) fn request(
        mut self,
        cmd: &ProcessBuilder,
        width: Option<DiagnosticWidth>,
    ) -> Option<Request> {
        self.diagnostic_width = width;
        let key = self.key;
        let request = self.prepare_request(cmd);
        if request.is_none() {
            tracing::trace!(%key, "build cache request rejected");
        }
        request
    }

    /// Locate a recorded file of a dependency in this worktree.
    fn dependency_path(&self, path: &RootedPath) -> Option<PathBuf> {
        let (root, relative) = match path {
            RootedPath::Ws(relative) => (self.cwd.as_path(), relative),
            RootedPath::BuildScriptOut { index, rel } => {
                (self.dependencies.script_outputs().nth(*index)?, rel)
            }
            RootedPath::Build(_) | RootedPath::Pkg(_) => return None,
        };
        let relative = paths::bytes2path(relative).ok()?;
        within_root(&relative).then(|| root.join(relative))
    }

    /// Check a recorded file of a dependency against this worktree. The
    /// request covers the other recorded files.
    fn matches_dependency_file(&self, file: &CandidateFile) -> bool {
        match (&file.path, &file.digest) {
            (RootedPath::Build(_) | RootedPath::Pkg(_), _) => true,
            (path, InputDigest::Blake3(expected)) => (self.dependency_path(path))
                .and_then(|path| file_digest(&path))
                .is_some_and(|digest| digest == *expected),
            _ => false,
        }
    }

    fn prepare_request(self, cmd: &ProcessBuilder) -> Option<Request> {
        if cmd.get_cwd()? != self.cwd
            || self.output.to_str()?.contains(['\n', '\r'])
            || self.package.to_str()?.contains(['\n', '\r', '='])
        {
            return None;
        }
        let Some(dependencies) = self.dependencies.snapshot(&self.cache) else {
            tracing::trace!("build cache bypass: dependency inputs not ready");
            return None;
        };
        let compiler = self.cache.toolchains.digest(
            cmd,
            &self.sysroot,
            &self.target_libdir,
            &self.cache.store.layout.root,
        )?;
        let mut hash = KeyHasher::new("rustc-request-v2");
        hash.hash_field("index", b"", self.key.as_hash());
        hash.hash_field("compiler", b"", compiler);
        if !self.dependencies.is_empty() {
            hash.hash_field("dependencies", b"", dependencies.digest);
        }
        let dependency_key = hash.checkpoint();
        hash_arguments(&mut hash, cmd, &self)?;
        let arguments = hash.checkpoint();
        if self.product.links_host_tool() {
            hash_linker(&mut hash, cmd, &self.sysroot, self.linker)?;
        }
        let linker = hash.checkpoint();
        // Other environment reads are reported in dep-info by env!/option_env!.
        for key in environment::COMPILER_ENVIRONMENT {
            let value = cmd.get_env(key);
            hash.opt_str_field(
                "env",
                key,
                match &value {
                    Some(v) => Some(v.to_str()?),
                    None => None,
                },
            );
        }
        self.hash_macro_environment(&mut hash, cmd)?;
        let environment = hash.checkpoint();
        for name in &self.outputs {
            hash.field("output", name.as_os_str().as_encoded_bytes());
        }
        let sources = package_snapshot(&self.package, &self.excluded, self.checkout.as_deref())?;
        for (path, target) in &sources.links {
            hash.field("symlink", path.as_os_str().as_encoded_bytes());
            hash.field("target", target.as_encoded_bytes());
        }
        for (path, digest) in &sources.files {
            hash.hash_field("source", path.as_os_str().as_encoded_bytes(), *digest);
        }
        let digest = hash.finish_hash();
        Some(Request {
            components: components::Components {
                compiler,
                dependencies: dependency_key,
                arguments,
                linker,
                environment,
                sources: digest,
            },
            dependencies,
            recipe: self,
            digest,
            sources,
        })
    }
}

// Normalize only complete arguments in positions controlled by Cargo. Literal
// user strings cannot collide with a path by spelling a replacement token.
fn hash_arguments(hash: &mut KeyHasher, cmd: &ProcessBuilder, recipe: &Recipe) -> Option<()> {
    // Only silent compilations and structured unused-extern reports
    // are replayable. No rendered warning can depend on this width.
    let mut args = cmd.get_args().enumerate().filter_map(|(position, arg)| {
        (!recipe
            .diagnostic_width
            .as_ref()
            .is_some_and(|width| width.matches(position, arg)))
        .then_some(arg)
    });
    // The names that replace the locations of the package in the outputs.
    let mut mapped = BTreeSet::new();
    let mut aliases = BTreeSet::new();
    let mut incremental = recipe.incremental.as_deref();
    while let Some(arg) = args.next() {
        let value = arg.to_str()?;
        if value == "--cfg" {
            // A literal cfg such as `linker="foo"` must not be treated as
            // a linker selection or normalized as a source path.
            let cfg = args.next()?.to_str()?;
            if cfg.starts_with('@') {
                return None;
            }
            hash.str_field("arg", value);
            hash.str_field("arg", cfg);
        } else if let Some(dir) = value.strip_prefix("incremental=") {
            // Only the exact directory chosen by Cargo may vary. The
            // compiler will validate its own session on the next local edit.
            if Path::new(dir) != incremental.take()? {
                return None;
            }
            hash.field("incremental", b"");
        } else if value == "--out-dir" {
            if Path::new(args.next()?) != recipe.output {
                return None;
            }
            hash.field("out-dir", b"");
        } else if value == "--extern" {
            let value = args.next()?.to_str()?;
            // Cargo injects this sysroot crate when compiling a macro.
            if recipe.product == Product::ProcMacro && value == "proc_macro" {
                hash.str_field("sysroot-extern", value);
                continue;
            }
            let (name, path) = value.split_once('=')?;
            let path = Path::new(path);
            if !recipe.dependencies.contains(path) {
                return None;
            }
            hash.str_field("extern", name);
            hash.field(
                "artifact",
                path.strip_prefix(&recipe.build)
                    .ok()?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if value == "-L" {
            let path = args.next()?.to_str()?;
            if let Some(path) = path.strip_prefix("native=") {
                let identity = recipe.dependencies.native.identity(Path::new(path))?;
                hash.field("native", identity.as_os_str().as_encoded_bytes());
                continue;
            }
            let path = Path::new(path.strip_prefix("dependency=")?);
            hash.field(
                "dependency",
                path.strip_prefix(&recipe.build)
                    .ok()?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if Path::new(arg) == recipe.source {
            let source = recipe.cwd.join(&recipe.source);
            hash.field(
                "input",
                source
                    .strip_prefix(&recipe.package)
                    .ok()?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
        } else if let Some(rule) = value.strip_prefix("--remap-path-prefix=") {
            let (from, to) = rule.rsplit_once('=')?;
            let from = Path::new(from);
            let is_portable = |package: &Path| {
                to.starts_with("/cargo/registry/")
                    || to.starts_with("/cargo/git/")
                    || (from == package && to.starts_with("/cargo/deps/"))
                    || (from == recipe.cwd && to == ".")
            };
            if let Ok(suffix) = recipe.package.strip_prefix(from)
                && is_portable(&recipe.package)
                && matches!(recipe.trim, TomlTrimPaths::All)
            {
                hash.field("registry", suffix.as_os_str().as_encoded_bytes());
                hash.str_field("mapped", to);
                mapped.insert(to);
            } else if recipe.resolved_package.starts_with(from)
                && is_portable(&recipe.resolved_package)
                && matches!(recipe.trim, TomlTrimPaths::All)
            {
                // Links on the way to the package do not matter if both of its
                // locations map to the same name.
                aliases.insert(to);
            } else if from == recipe.build {
                hash.str_field("mapped-build", to);
            } else {
                hash.str_field("arg", value);
            }
        } else if let Some(driver) = value.strip_prefix("linker=")
            && recipe.product.links_host_tool()
        {
            // Only accept an explicit selection of the same GNU driver
            // we fingerprint below. Preserve its spelling in the request.
            if driver != "cc"
                && Path::new(driver) != paths::resolve_executable(Path::new("cc")).ok()?
            {
                return None;
            }
            hash.str_field("host-linker", driver);
        } else if value.starts_with('@')
            // A configured cross linker is never invoked when emitting
            // metadata alone. Still key its full argument below.
            || (value.starts_with("linker=") && !recipe.mode.is_check())
            || value == "-l"
            || value.ends_with(".json")
        {
            return None;
        } else {
            hash.str_field("arg", value);
        }
    }
    if incremental.is_some() {
        return None;
    }
    if !aliases.is_subset(&mapped) {
        return None;
    }
    // Even an empty rlib can embed absolute source paths in metadata.
    if mapped.is_empty() {
        hash.field("cwd", recipe.package.as_os_str().as_encoded_bytes());
        if matches!(recipe.trim, TomlTrimPaths::Object) {
            hash.field("workspace", recipe.cwd.as_os_str().as_encoded_bytes());
        }
    }
    Some(())
}

/// Keep rustc's spelling in dep-info, but look up the bytes by the name
/// visited during the tree walk. In particular, a/../b requires a real,
/// searchable directory a. A lexical pop alone would accept a missing
/// directory or change the meaning of a symlink.
fn verified_input<'a>(
    root: &Path,
    relative: &Path,
    files: &'a BTreeMap<PathBuf, ContentHash>,
) -> Option<&'a ContentHash> {
    if relative.to_str()?.contains(['\r', '\n', '\0']) {
        return None;
    }
    if let Some(digest) = files.get(relative) {
        return Some(digest);
    }
    files.get(&fingerprint::confined_file(root, relative)?)
}

/// Only the owning script's tree can be relocated, even when the
/// compiler also has evidence for a sibling producer in the build root.
fn within_root(relative: &Path) -> bool {
    let mut depth = 0usize;
    for component in relative.components() {
        match component {
            std::path::Component::Normal(_) => depth += 1,
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir if depth != 0 => depth -= 1,
            _ => return false,
        }
    }
    depth > 0
}

fn file_digest(path: &Path) -> Option<ContentHash> {
    digest_with_buffer(fs::File::open(path).ok()?, &mut [0; 64 * 1024])
}

fn digest_with_buffer(file: fs::File, buffer: &mut [u8]) -> Option<ContentHash> {
    Some(hash_input(file, buffer)?.finalize().into())
}

fn hash_input(file: fs::File, buffer: &mut [u8]) -> Option<blake3::Hasher> {
    let started = tracing::enabled!(tracing::Level::TRACE).then(std::time::Instant::now);
    let hasher = super::store::copy_and_hash(file, io::sink(), buffer).ok()?;
    if let Some(started) = started {
        tracing::trace!(bytes = hasher.count(), elapsed = ?started.elapsed(), "build cache input hashed");
    }
    Some(hasher)
}

// Restrict host linking to the verified default driver and tool search path.
// As for rustc itself, require a stable installation during the build.
fn hash_linker(
    hash: &mut KeyHasher,
    cmd: &ProcessBuilder,
    sysroot: &Path,
    selection: options::LinkerSelection,
) -> Option<()> {
    // The compiler can run in a different working directory. Only resolve
    // the inherited search path when every entry is absolute.
    let path = cmd.get_env("PATH")?;
    if cmd.get_envs().contains_key("PATH")
        || std::env::split_paths(&path).any(|entry| !entry.is_absolute())
    {
        return None;
    }
    // A custom search path can select tools or archives outside the
    // installation we verified, even for a dependency-free crate.
    for name in [
        "COMPILER_PATH",
        "GCC_EXEC_PREFIX",
        "LIBRARY_PATH",
        "LD_RUN_PATH",
        "LD_PRELOAD",
    ] {
        if cmd.get_env(name).is_some() {
            return None;
        }
    }
    hash.field("link-path", path.as_encoded_bytes());
    // On GNU hosts rustc can prepend its own driver shim to the
    // linker's search path. Fingerprint both the shim and rust-lld.
    let bin = sysroot.join("lib/rustlib/x86_64-unknown-linux-gnu/bin");
    // The user-supplied native identity must also cover any implicit
    // driver search paths, wrappers, startup objects and libraries. Never
    // run a discovered tool to ask it which linker it would invoke.
    let selected = match selection {
        options::LinkerSelection::Default => None,
        options::LinkerSelection::Mold => Some("ld.mold"),
        options::LinkerSelection::Lld => Some("ld.lld"),
        options::LinkerSelection::Bfd => Some("ld.bfd"),
    };
    let selected = selected
        .map(|name| paths::resolve_executable(Path::new(name)))
        .transpose()
        .ok()?;
    for tool in [
        paths::resolve_executable(Path::new("cc")).ok()?,
        paths::resolve_executable(Path::new("ld")).ok()?,
        bin.join("gcc-ld/ld.lld"),
        bin.join("rust-lld"),
    ]
    .into_iter()
    .chain(selected)
    {
        #[cfg(target_os = "linux")]
        if !can_execute(&tool) {
            return None;
        }
        hash.hash_field(
            "linker",
            tool.as_os_str().as_encoded_bytes(),
            file_digest(&tool)?,
        );
    }
    Some(())
}

/// A driver can skip a PATH candidate that the current user cannot run.
/// Checking mode bits alone ignores ownership, ACLs and noexec mounts.
#[cfg(target_os = "linux")]
fn can_execute(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: the NUL-terminated path stays alive for the duration of the call.
    unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

#[derive(Debug, Default)]
pub(crate) struct PackageSources {
    files: BTreeMap<PathBuf, ContentHash>,
    large_files: BTreeMap<PathBuf, u64>,
    links: BTreeMap<PathBuf, OsString>,
}

/// Capture the entire unpacked package before invoking rustc. This covers
/// newly discovered reads, deletions and changes to shadowing module paths.
fn package_snapshot(
    root: &Path,
    excluded: &[PathBuf],
    checkout: Option<&Path>,
) -> Option<PackageSources> {
    // The checkout's administrative files contain machine-local data. A
    // compiler read there cannot be recorded because it won't have a digest.
    if !unambiguous_modules(excluded) {
        return None;
    }
    let mut sources = PackageSources::default();
    visit_inputs(
        root,
        checkout,
        |entry| package_entry(entry, excluded),
        |relative, file, link, buffer| {
            if let Some(link) = link {
                sources.links.insert(relative.to_owned(), link.to_owned());
            }
            let hasher = hash_input(file, buffer)?;
            if hasher.count() >= 64 * 1024 {
                sources
                    .large_files
                    .insert(relative.to_owned(), hasher.count());
            }
            sources
                .files
                .insert(relative.to_owned(), hasher.finalize().into());
            Some(())
        },
    )?;
    Some(sources)
}

// A sibling foo.rs may be the only input in dep-info. Adding foo/mod.rs
// under an omitted output directory makes that module ambiguous to rustc.
// Check both before reuse and after compilation, including read errors.
fn unambiguous_modules(excluded: &[PathBuf]) -> bool {
    excluded.iter().all(|dir| {
        matches!(dir.join("mod.rs").try_exists(), Ok(false))
            && matches!(dir.with_added_extension("rs").try_exists(), Ok(false))
    })
}

/// Find the directories at the root of a package that a tool has marked as a
/// cache, such as the build directory of another workspace.
fn cache_directories(root: &Path) -> Option<Vec<PathBuf>> {
    let mut directories = Vec::new();
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        if entry.file_type().ok()?.is_dir()
            && (entry.path().join("CACHEDIR.TAG").try_exists()).ok()?
        {
            directories.push(entry.path());
        }
    }
    directories.sort();
    Some(directories)
}

fn package_entry(entry: &walkdir::DirEntry, excluded: &[PathBuf]) -> bool {
    entry.depth() != 1
        || (entry.file_name() != ".git"
            && !(entry.file_type().is_dir() && excluded.iter().any(|path| entry.path() == path)))
}

fn snapshot(
    root: &Path,
    include: impl FnMut(&walkdir::DirEntry) -> bool,
) -> Option<BTreeMap<PathBuf, ContentHash>> {
    let mut sources = BTreeMap::new();
    visit_inputs(root, None, include, |relative, file, _, buffer| {
        let digest = digest_with_buffer(file, buffer)?;
        sources.insert(relative.to_owned(), digest);
        Some(())
    })?;
    Some(sources)
}

/// Re-read the tree without allocating a second map. Stop on the first
/// addition or changed input. The final count also catches deletions.
fn unchanged_inputs(
    root: &Path,
    excluded: &[PathBuf],
    checkout: Option<&Path>,
    expected: &PackageSources,
) -> bool {
    if !unambiguous_modules(excluded) {
        return false;
    }
    visit_inputs(
        root,
        checkout,
        |entry| package_entry(entry, excluded),
        |relative, file, link, buffer| {
            if expected.links.get(relative).map(OsString::as_os_str) != link {
                return None;
            }
            let digest = expected.files.get(relative)?;
            // Reject a resized large input before rereading it. Metadata alone
            // cannot prove equality. A writer with an existing writable mapping
            // can change bytes without another timestamp update.
            if let Some(&size) = expected.large_files.get(relative)
                && file.metadata().ok()?.len() != size
            {
                tracing::trace!("build cache input size changed");
                return None;
            }
            (*digest == digest_with_buffer(file, buffer)?).then_some(())
        },
    ) == Some(expected.files.len())
}

fn visit_inputs(
    root: &Path,
    checkout: Option<&Path>,
    include: impl FnMut(&walkdir::DirEntry) -> bool,
    mut visit: impl FnMut(&Path, fs::File, Option<&OsStr>, &mut [u8]) -> Option<()>,
) -> Option<usize> {
    // Avoid clearing a large buffer for each file in packages with many
    // small modules.
    let mut buffer = vec![0; 64 * 1024];
    let mut count = 0;
    let links = std::cell::OnceCell::new();
    // A link that is part of a checkout has to stay inside. Any other link to
    // the package is only a part of its location.
    let follow_root = checkout.is_none();
    for entry in walkdir::WalkDir::new(root)
        .follow_root_links(follow_root)
        .into_iter()
        .filter_entry(include)
    {
        let entry = entry.ok()?;
        if entry.file_type().is_dir() || (entry.depth() == 0 && follow_root) {
            continue;
        }
        if count >= 4096 {
            return None;
        }
        let relative = entry.path().strip_prefix(root).ok()?;
        if relative.to_str()?.contains(['\n', '\r']) {
            return None;
        }
        if entry.file_type().is_file() {
            visit(
                relative,
                fs::File::open(entry.path()).ok()?,
                None,
                &mut buffer,
            )?;
        } else if entry.file_type().is_symlink() {
            let target = fs::read_link(entry.path()).ok()?;
            let links = links.get_or_init(|| crate::sources::git::CheckoutLinks::new(checkout?));
            let file = links.as_ref()?.open(entry.path(), &target)?;
            visit(relative, file, Some(target.as_os_str()), &mut buffer)?;
        } else {
            return None;
        }
        count += 1;
    }
    Some(count)
}

pub(crate) enum Restore<T> {
    Staged(T),
    Miss(Miss),
}

pub(crate) enum Capture {
    Prepared(Publication),
    Rejected(PublicationStatus),
    Withheld(macros::Withheld),
}

pub(crate) struct Request {
    components: components::Components,
    recipe: Recipe,
    dependencies: dependencies::Snapshot,
    digest: ContentHash,
    sources: PackageSources,
}

/// Only a known path-free report may be replayed across worktrees.
#[derive(Serialize, Deserialize)]
enum Diagnostics {
    Silent,
    EmptyUnusedExterns,
    UnusedExterns(Vec<String>),
}

impl Diagnostics {
    const PREFIX: &str =
        r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":"#;
    const LIMIT: u64 = 16 * 1024;

    fn read(path: &Path) -> Option<Self> {
        let text = match fs::metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(Self::Silent),
            Ok(meta) if meta.len() <= Self::LIMIT => fs::read_to_string(path).ok()?,
            _ => return None,
        };
        // Refuse additional diagnostics, fields and unexpected lint levels.
        let array = text
            .trim_end()
            .strip_prefix(Self::PREFIX)?
            .strip_suffix('}')?;
        let names: Vec<String> = serde_json::from_str(array).ok()?;
        if names.is_empty() {
            Some(Self::EmptyUnusedExterns)
        } else if names.iter().all(|name| valid_env_name(name)) {
            Some(Self::UnusedExterns(names))
        } else {
            None
        }
    }

    fn message(&self) -> CargoResult<Option<String>> {
        let names = match self {
            Self::Silent => return Ok(None),
            Self::EmptyUnusedExterns => &[][..],
            Self::UnusedExterns(names) => names.as_slice(),
        };
        anyhow::ensure!(
            names.iter().all(|name| valid_env_name(name)),
            "invalid extern name"
        );
        let message = format!("{}{}}}", Self::PREFIX, serde_json::to_string(names)?);
        anyhow::ensure!(
            message.len() as u64 <= Self::LIMIT,
            "oversized extern report"
        );
        Ok(Some(message))
    }
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    diagnostics: Diagnostics,
    files: BTreeMap<PathBuf, StoredFile>,
    request: ContentHash,
    inputs: Vec<CandidateFile>,
    env: Vec<CandidateEnv>,
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Avoid downloading other variants of the same request. Cargo synthesizes
/// some variables for the compiler, so their values are unknown here.
fn matches_inherited_env(
    candidate: &Candidate,
    digest: impl Fn(&str) -> Option<ContentHash>,
) -> bool {
    candidate.env.iter().all(|env| {
        let name = env.name.as_str();
        if !valid_env_name(name) {
            return false;
        }
        if name.starts_with("CARGO")
            || name.starts_with("RUST")
            || name == "OUT_DIR"
            || name == paths::dylib_path_envvar()
        {
            return true;
        }
        env.value_hash == digest(name)
    })
}

fn env_digest(cmd: &ProcessBuilder, name: &str) -> Option<ContentHash> {
    cmd.get_env(name)
        .map(|v| ContentHash::of_bytes(v.as_encoded_bytes()))
}

struct Conditions {
    digest: ContentHash,
    out_dir: Option<ContentHash>,
}

impl Conditions {
    fn env_digest(&self, cmd: &ProcessBuilder, name: &str) -> Option<ContentHash> {
        if name == "OUT_DIR" && self.out_dir.is_some() {
            return self.out_dir;
        }
        env_digest(cmd, name)
    }
}

impl Request {
    pub(crate) fn outcomes(&self) -> Admission<'_> {
        Admission {
            key: self.recipe.key,
            outcomes: &self.recipe.cache.compilations,
        }
    }

    pub(crate) fn project(
        &self,
        cmd: &ProcessBuilder,
    ) -> io::Result<Option<dependencies::Projection>> {
        self.recipe.dependencies.project(cmd, &self.recipe.build)
    }

    fn relocation_root(&self) -> Option<&Path> {
        match self.recipe.generated_root.as_ref()? {
            GeneratedRoot::Local(path) => Some(path),
            GeneratedRoot::Registry {
                path,
                name,
                checksum,
            } => {
                // Bind both the immutable release and the actual unpacked
                // tree. A locally edited registry source loses its grant.
                let mut hash = KeyHasher::new("cargo-generated-package-v1");
                hash.str_field("checksum", checksum);
                for (relative, digest) in &self.sources.files {
                    hash.hash_field("source", relative.as_os_str().as_encoded_bytes(), *digest);
                }
                let pin = hash.finish_hash();
                tracing::trace!(pin = %format_args!("{name}@{pin}"), "generated source pin");
                self.recipe
                    .cache
                    .generated_packages
                    .registry
                    .contains(&(name.clone(), pin))
                    .then_some(path)
            }
        }
    }

    // Dep-info cannot distinguish literal paths from paths derived from
    // OUT_DIR. An explicit contract is required even with full trimming.
    fn conditions(&self, cmd: &ProcessBuilder, inputs: &[CandidateFile]) -> Conditions {
        let mut generated = inputs
            .iter()
            .filter_map(|input| match &input.path {
                RootedPath::Build(path) => Some(path),
                _ => None,
            })
            .peekable();
        if generated.peek().is_none() {
            return Conditions {
                digest: self.digest,
                out_dir: None,
            };
        }
        let mut hash = KeyHasher::new("rustc-generated-inputs-v1");
        hash.hash_field("request", b"", self.digest);
        // Only the package's own generated reads may be relocated. The
        // snapshot and dep-info checks still require each file by content.
        let out_dir = self
            .relocation_root()
            .filter(|root| cmd.get_env("OUT_DIR").as_deref() == Some(root.as_os_str()))
            .and_then(|root| root.strip_prefix(&self.recipe.build).ok())
            .filter(|root| {
                generated.all(|bytes| {
                    paths::bytes2path(bytes)
                        .is_ok_and(|path| path.strip_prefix(root).is_ok_and(within_root))
                })
            });
        if let Some(root) = out_dir {
            hash.field("generated-root", root.as_os_str().as_encoded_bytes());
        } else {
            hash.field("build", self.recipe.build.as_os_str().as_encoded_bytes());
        }
        Conditions {
            digest: hash.finish_hash(),
            out_dir: out_dir.map(|root| ContentHash::of_bytes(root.as_os_str().as_encoded_bytes())),
        }
    }

    fn unchanged(&self) -> bool {
        self.recipe
            .dependencies
            .snapshot(&self.recipe.cache)
            .is_some_and(|current| current.digest == self.dependencies.digest)
            && unchanged_inputs(
                &self.recipe.package,
                &self.recipe.excluded,
                self.recipe.checkout.as_deref(),
                &self.sources,
            )
    }

    fn lookup(&self, cmd: &ProcessBuilder) -> Result<Matched, Miss> {
        let mut reason = Miss::EmptyIndex;
        let mut compare = None;
        let store = &self.recipe.cache.store;
        for candidate in store.read_index(self.recipe.key).candidates {
            let conditions = self.conditions(cmd, &candidate.files);
            let digest = conditions.digest;
            if candidate.request != Some(digest) {
                if matches!(reason, Miss::EmptyIndex) {
                    reason = Miss::RequestMismatch;
                    compare = candidate.request;
                }
                continue;
            }
            if candidate.env.iter().any(|env| {
                !valid_env_name(&env.name)
                    || env.value_hash != conditions.env_digest(cmd, &env.name)
            }) {
                if !matches!(reason, Miss::ManifestUnavailable) {
                    reason = Miss::EnvironmentMismatch;
                }
                continue;
            }
            if !(candidate.files.iter()).all(|file| self.recipe.matches_dependency_file(file)) {
                if !matches!(reason, Miss::ManifestUnavailable) {
                    reason = Miss::SourceMismatch;
                }
                continue;
            }
            reason = Miss::ManifestUnavailable;
            if let LoadedManifest::Found(_pin, manifest) =
                store.load_manifest::<Manifest>(candidate.entry)
                && manifest.request == digest
                && manifest.inputs == candidate.files
                && manifest.env == candidate.env
            {
                return Ok(Matched {
                    entry: candidate.entry,
                    manifest,
                });
            }
        }
        // Defer diagnostic I/O until all candidates have been tried.
        if matches!(reason, Miss::RequestMismatch)
            && let Some(request) = compare
            && let Some(detail) = self.components.mismatch(store, request)
        {
            reason = detail;
        }
        tracing::trace!(key = %self.recipe.key, ?reason, "build cache miss");
        Err(reason)
    }

    pub(crate) fn record(
        self,
        cmd: &ProcessBuilder,
        dep_info: &Path,
        started: filetime::FileTime,
        observation: Observation,
        projection: Option<&dependencies::Projection>,
    ) -> CargoResult<Capture> {
        let recipe = &self.recipe;
        let Some(diagnostics) = Diagnostics::read(&recipe.messages) else {
            return Ok(Capture::Rejected(PublicationStatus::Diagnostics));
        };
        let projection = projection.map(dependencies::Projection::directory);
        let dependency_files = match self.review(observation, projection) {
            Ok(files) => files,
            Err(withheld) => return Ok(Capture::Withheld(withheld)),
        };
        // Observe readiness *before* the final snapshot. A producer may
        // finish during this check or while objects are being captured.
        let provisional = !recipe
            .dependencies
            .producers
            .is_subset(&recipe.cache.pipeline.lock().unwrap().completed);
        if !self.unchanged() {
            return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
        }
        let dep = fingerprint::parse_rustc_dep_info(dep_info)?;
        let mut inputs = Vec::new();
        for path in dep.files.keys() {
            let path = recipe.cwd.join(path);
            if paths::mtime(&path)? >= started {
                return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
            }
            // OUT_DIR can be nested in the package. Prefer the verified
            // build tree when validating generated files.
            let (path, digest) = if let Ok(relative) = path.strip_prefix(&recipe.build)
                && let Some(digest) =
                    verified_input(&recipe.build, relative, &self.dependencies.generated)
            {
                (
                    RootedPath::Build(paths::path2bytes(relative)?.to_vec()),
                    digest,
                )
            } else if let Ok(relative) = path.strip_prefix(&recipe.package)
                && let Some(digest) = verified_input(&recipe.package, relative, &self.sources.files)
            {
                (
                    RootedPath::Pkg(paths::path2bytes(relative)?.to_vec()),
                    digest,
                )
            } else {
                return Ok(Capture::Rejected(PublicationStatus::UnverifiedInput));
            };
            inputs.push(CandidateFile {
                path,
                digest: InputDigest::Blake3(*digest),
            });
        }
        if inputs.is_empty() {
            return Ok(Capture::Rejected(PublicationStatus::MissingInputs));
        }
        for path in dependency_files {
            let Some(location) = recipe.dependency_path(&path) else {
                return Ok(Capture::Rejected(PublicationStatus::UnverifiedInput));
            };
            // Check the time last, so that an edit during the read counts.
            let Some(digest) = file_digest(&location)
                .filter(|_| paths::mtime(&location).is_ok_and(|mtime| mtime < started))
            else {
                return Ok(Capture::Rejected(PublicationStatus::ChangedInputs));
            };
            inputs.push(CandidateFile {
                path,
                digest: InputDigest::Blake3(digest),
            });
        }
        inputs.sort_by(|a, b| a.path.cmp(&b.path));
        let conditions = self.conditions(cmd, &inputs);
        let mut env = Vec::new();
        for (name, value) in dep.env {
            if !valid_env_name(&name)
                || cmd.get_env(&name).as_deref() != value.as_deref().map(std::ffi::OsStr::new)
            {
                return Ok(Capture::Rejected(PublicationStatus::EnvironmentMismatch));
            }
            env.push(CandidateEnv {
                value_hash: conditions.env_digest(cmd, &name),
                name,
            });
        }
        env.sort_by(|a, b| a.name.cmp(&b.name));
        let store = &recipe.cache.store;
        let mut files = BTreeMap::new();
        for name in &recipe.outputs {
            let path = recipe.output.join(name);
            if !path.symlink_metadata()?.is_file() {
                return Ok(Capture::Rejected(PublicationStatus::OutputLayout));
            }
            let Some(hash) = artifact_digest(&path, recipe)? else {
                return Ok(Capture::Rejected(PublicationStatus::EmbeddedPath));
            };
            let object = store.store_object(&path, hash)?;
            files.insert(name.clone(), object.file);
        }
        let manifest = Manifest {
            diagnostics,
            files,
            request: conditions.digest,
            inputs,
            env,
        };
        let (entry, _pin) = store.write_manifest(&manifest)?;
        let _ = self.components.remember(store, manifest.request);
        Ok(Capture::Prepared(Publication {
            cache: recipe.cache.clone(),
            key: recipe.key,
            validation: provisional.then(|| pipeline::Validation::capture(self)),
            candidate: Candidate {
                request: Some(manifest.request),
                entry,
                files: manifest.inputs,
                env: manifest.env,
            },
        }))
    }
}

/// Scan and hash in a single pass, carrying enough bytes between reads
/// to catch paths split across buffer boundaries.
fn artifact_digest(path: &Path, recipe: &Recipe) -> io::Result<Option<ContentHash>> {
    use std::io::Read as _;

    let mut roots = vec![&recipe.build, &recipe.output];
    if matches!(recipe.trim, TomlTrimPaths::All) {
        roots.push(&recipe.cwd);
        roots.push(&recipe.package);
        roots.push(&recipe.resolved_package);
    }
    let patterns = roots
        .iter()
        .map(|root| memchr::memmem::Finder::new(root.as_os_str().as_encoded_bytes()))
        .collect::<Vec<_>>();
    let overlap = patterns
        .iter()
        .map(|p| p.needle().len())
        .max()
        .unwrap()
        .saturating_sub(1);
    let mut bytes = vec![0; 64 * 1024 + overlap];
    let mut retained = 0;
    let mut hash = blake3::Hasher::new();
    let mut file = fs::File::open(path)?;
    loop {
        let n = file.read(&mut bytes[retained..])?;
        if n == 0 {
            break;
        }
        let end = retained + n;
        if patterns.iter().any(|p| p.find(&bytes[..end]).is_some()) {
            return Ok(None);
        }
        hash.update(&bytes[retained..end]);
        retained = overlap.min(end);
        bytes.copy_within(end - retained..end, 0);
    }
    Ok(Some(hash.finalize().into()))
}

/// The store's shared lock keeps the manifest and its objects alive until
/// the writer publishes the local fingerprint and commits this index update.
pub(crate) struct Publication {
    validation: Option<Box<pipeline::Validation>>,
    cache: Arc<UnitCache>,
    key: LookupKey,
    candidate: Candidate,
}

struct Matched {
    entry: ContentHash,
    manifest: Manifest,
}

impl Publication {
    pub(crate) fn entry(&self) -> ContentHash {
        self.candidate.entry
    }

    pub(crate) fn publish(self, report: Option<&report::Measurement>) -> PublicationStatus {
        // A retry closes admission before draining the remaining workers.
        // Successful workers can still publish concurrently with one another.
        let attempt = self.cache.admission.read().unwrap();
        if matches!(*attempt, pipeline::Attempt::Abandoned) {
            return PublicationStatus::Abandoned;
        }
        if let Some(validation) = self.validation {
            return self
                .cache
                .defer(self.key, self.candidate, validation, report);
        }
        self.cache.publish(self.key, self.candidate)
    }
}

impl UnitCache {
    fn publish(&self, key: LookupKey, candidate: Candidate) -> PublicationStatus {
        let upload = self.persistence.as_ref().map(|_| candidate.clone());
        if let Err(error) = self.store.update_index(key, candidate) {
            tracing::debug!(%error, "failed to publish cached compilation");
            return PublicationStatus::IndexError;
        }
        let (Some(candidate), Some(tier)) = (upload, &self.persistence) else {
            return PublicationStatus::Local;
        };
        if tier.schedule(key, &candidate).is_err() {
            tracing::debug!("could not queue storage upload");
            PublicationStatus::QueueError
        } else {
            PublicationStatus::Submitted
        }
    }
}

/// Each field is a sequence of length-delimited bytes. Field names define
/// arity and separate normalized paths from literal command arguments.
struct KeyHasher(blake3::Hasher);

impl KeyHasher {
    fn new(domain: &str) -> Self {
        let mut hash = Self(blake3::Hasher::new());
        hash.bytes(domain.as_bytes());
        hash
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0.update(&(bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    fn field(&mut self, tag: &str, value: &[u8]) {
        self.bytes(tag.as_bytes());
        self.bytes(value);
    }

    fn str_field(&mut self, tag: &str, value: &str) {
        self.field(tag, value.as_bytes());
    }

    fn opt_str_field(&mut self, tag: &str, key: &str, value: Option<&str>) {
        self.str_field(tag, key);
        match value {
            Some(value) => self.str_field("present", value),
            None => self.field("absent", b""),
        }
    }

    fn hash_field(&mut self, tag: &str, name: &[u8], digest: ContentHash) {
        self.field(tag, name);
        self.bytes(digest.to_hex().as_str().as_bytes());
    }

    fn checkpoint(&self) -> ContentHash {
        self.0.finalize().into()
    }

    fn finish_hash(self) -> ContentHash {
        self.0.finalize().into()
    }

    fn finish_key(self) -> LookupKey {
        LookupKey::from_hash(self.finish_hash())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn linker_requires_effective_execute_access() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ld.bfd");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!can_execute(&path));
        // Root can execute a file if any execute bit is set.
        if path.metadata().unwrap().uid() != 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o645)).unwrap();
            assert!(!can_execute(&path));
        }
    }

    #[test]
    fn cancelled_directory_must_be_real_and_confined() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("input"), "ok").unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let files = BTreeMap::from([(PathBuf::from("input"), ContentHash::of_bytes(b"ok"))]);
        let accepts = |path: &str| verified_input(root, Path::new(path), &files).is_some();
        assert!(accepts("src/../input"));
        assert!(within_root(Path::new("src/../input")));
        assert!(!within_root(Path::new("../sibling/input")));
        assert!(!within_root(Path::new("src/../../sibling/input")));
        for path in [
            "../input",
            "src/../../input",
            "missing/../input",
            "input/../input",
            "/input",
        ] {
            assert!(!accepts(path), "{path}");
        }
        #[cfg(unix)]
        {
            fs::remove_dir(root.join("src")).unwrap();
            std::os::unix::fs::symlink(root, root.join("src")).unwrap();
            assert!(!accepts("src/../input"));
        }
    }

    #[test]
    fn command_fields_are_ordered_and_unambiguous() {
        let digest = |args: &[&str]| {
            let mut hash = KeyHasher::new("test");
            for arg in args {
                hash.str_field("arg", arg);
            }
            hash.finish_hash()
        };
        assert_ne!(digest(&["a", "bc"]), digest(&["ab", "c"]));
        assert_ne!(digest(&["a", "b"]), digest(&["b", "a"]));
        let mut output = KeyHasher::new("test");
        output.field("out-dir", b"");
        assert_ne!(output.finish_hash(), digest(&["out-dir"]));
    }

    #[test]
    fn only_replay_path_free_extern_reports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages");
        let read = |array: &str| {
            let report = format!("{}{array}}}", Diagnostics::PREFIX);
            fs::write(&path, &report).unwrap();
            Diagnostics::read(&path)
        };
        for names in ["[]", r#"["first","second_2"]"#] {
            let report = read(names).unwrap();
            assert_eq!(
                report.message().unwrap().unwrap(),
                fs::read_to_string(&path).unwrap()
            );
        }
        assert!(read(r#"["/path"]"#).is_none());
        assert!(read("[]}\n{").is_none());
        assert!(read(r#"[],"rendered":"a warning""#).is_none());
    }

    #[test]
    fn recheck_complete_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let module = root.join("module.rs");
        let extra = root.join("added.rs");
        let bytes = vec![1; 64 * 1024 + 3];
        fs::write(&module, &bytes).unwrap();
        fs::write(root.join("empty"), "").unwrap();
        let expected = package_snapshot(root, &[], None).unwrap();
        assert_eq!(
            expected.files[Path::new("module.rs")],
            ContentHash::of_bytes(&bytes)
        );
        assert!(unchanged_inputs(root, &[], None, &expected));
        fs::write(&extra, "").unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
        fs::remove_file(extra).unwrap();
        fs::write(&module, vec![2; bytes.len()]).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
        fs::remove_file(module).unwrap();
        assert!(!unchanged_inputs(root, &[], None, &expected));
    }

    #[test]
    fn restored_mtime_does_not_hide_large_package_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        fs::write(&path, vec![1; 128 * 1024]).unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let expected = package_snapshot(dir.path(), &[], None).unwrap();
        assert!(unchanged_inputs(dir.path(), &[], None, &expected));
        assert_eq!(expected.large_files[Path::new("input")], 128 * 1024);
        fs::write(&path, vec![2; 256 * 1024]).unwrap();
        assert!(!unchanged_inputs(dir.path(), &[], None, &expected));
        fs::write(&path, vec![2; 128 * 1024]).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert!(!unchanged_inputs(dir.path(), &[], None, &expected));
    }

    #[test]
    fn changed_package_bytes_change_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let package = tmp.path().join("pkg");
        fs::create_dir(&package).unwrap();
        fs::write(package.join("input"), "one").unwrap();
        let before = package_snapshot(&package, &[], None).unwrap();
        fs::write(package.join("input"), "two").unwrap();
        assert_ne!(
            before.files,
            package_snapshot(&package, &[], None).unwrap().files
        );
    }
}
