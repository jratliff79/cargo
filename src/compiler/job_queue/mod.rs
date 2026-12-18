//! Management of the interaction between the main `cargo` and all spawned jobs.
//!
//! ## Overview
//!
//! This module implements a job queue. A job here represents a unit of work,
//! which is roughly a rustc invocation, a build script run, or just a no-op.
//! The job queue primarily handles the following things:
//!
//! * Spawns workers for builds and runs fresh jobs on the scheduler thread
//!     to avoid the overhead of starting a worker.
//! * Controls the number of concurrency. It allocates and manages [`jobserver`]
//!     tokens to each spawned off rustc and build scripts.
//! * Manages the communication between the main `cargo` process and its
//!     spawned jobs. Those [`Message`]s are sent over a [`Queue`] shared
//!     across threads.
//! * Schedules the execution order of each [`Job`]. Priorities are determined
//!     when calling [`JobQueue::enqueue`] to enqueue a job. The scheduling is
//!     relatively rudimentary and could likely be improved.
//!
//! A rough outline of building a queue and executing jobs is:
//!
//! 1. [`JobQueue::new`] to simply create one queue.
//! 2. [`JobQueue::enqueue`] to add new jobs onto the queue.
//! 3. Consumes the queue and executes all jobs via [`JobQueue::execute`].
//!
//! The primary loop happens insides [`JobQueue::execute`], which is effectively
//! [`DrainState::drain_the_queue`]. [`DrainState`] is, as its name tells,
//! the running state of the job queue getting drained.
//!
//! ## Jobserver
//!
//! As of Feb. 2023, Cargo and rustc have a relatively simple jobserver
//! relationship with each other. They share a single jobserver amongst what
//! is potentially hundreds of threads of work on many-cored systems.
//! The jobserver could come from either the environment (e.g., from a `make`
//! invocation), or from Cargo creating its own jobserver server if there is no
//! jobserver to inherit from.
//!
//! Cargo wants to complete the build as quickly as possible, fully saturating
//! all cores (as constrained by the `-j=N`) parameter. Cargo also must not spawn
//! more than N threads of work: the total amount of tokens we have floating
//! around must always be limited to N.
//!
//! It is not really possible to optimally choose which crate should build
//! first or last; nor is it possible to decide whether to give an additional
//! token to rustc first or rather spawn a new crate of work. The algorithm in
//! Cargo prioritizes spawning as many crates (i.e., rustc processes) as
//! possible. In short, the jobserver relationship among Cargo and rustc
//! processes is **1 `cargo` to N `rustc`**. Cargo knows nothing beyond rustc
//! processes in terms of parallelism[^parallel-rustc].
//!
//! We integrate with the [jobserver] crate, originating from GNU make
//! [POSIX jobserver], to make sure that build scripts which use make to
//! build C code can cooperate with us on the number of used tokens and
//! avoid overfilling the system we're on.
//!
//! ## Scheduling
//!
//! The current scheduling algorithm is not really polished. It is simply based
//! on a dependency graph [`DependencyQueue`]. We continue adding nodes onto
//! the graph until we finalize it. When the graph gets finalized, it finds the
//! sum of the cost of each dependencies of each node, including transitively.
//! The sum of dependency cost turns out to be the cost of each given node.
//!
//! At the time being, the cost is just passed as a fixed placeholder in
//! [`JobQueue::enqueue`]. In the future, we could explore more possibilities
//! around it. For instance, we start persisting timing information for each
//! build somewhere. For a subsequent build, we can look into the historical
//! data and perform a PGO-like optimization to prioritize jobs, making a build
//! fully pipelined.
//!
//! ## Message queue
//!
//! Each spawned thread running a process uses the message queue [`Queue`] to
//! send messages back to the main thread (the one running `cargo`).
//! The main thread coordinates everything, and handles printing output.
//!
//! It is important to be careful which messages use [`push`] vs [`push_bounded`].
//! `push` is for priority messages (like tokens, or "finished") where the
//! sender shouldn't block. We want to handle those so real work can proceed
//! ASAP.
//!
//! Workers use `push_bounded` for stdout and stderr to limit memory use.
//! Once the message queue reaches its bound, workers wait for the scheduler
//! to make room. If the scheduler unwinds, it closes bounded delivery before
//! joining the workers so they can discard undeliverable output and finish.
//!
//! The rustfix diagnostic server and jobserver helper use `push` because
//! dropping their handles can wait for the threads to exit. They must be
//! able to send messages even when the queue is full.
//!
//! To access the message queue, each running `Job` is given its own [`JobState`],
//! containing everything it needs to communicate with the main thread.
//!
//! See [`Message`] for all available message kinds.
//!
//! [^parallel-rustc]: In fact, `jobserver` that Cargo uses also manages the
//!     allocation of tokens to rustc beyond the implicit token each rustc owns
//!     (i.e., the ones used for parallel LLVM work and parallel rustc threads).
//!     See also ["Rust Compiler Development Guide: Parallel Compilation"]
//!     and [this comment][rustc-codegen] in rust-lang/rust.
//!
//! ["Rust Compiler Development Guide: Parallel Compilation"]: https://rustc-dev-guide.rust-lang.org/parallel-rustc.html
//! [rustc-codegen]: https://github.com/rust-lang/rust/blob/5423745db8b434fcde54888b35f518f00cce00e4/compiler/rustc_codegen_ssa/src/back/write.rs#L1204-L1217
//! [jobserver]: https://docs.rs/jobserver
//! [POSIX jobserver]: https://www.gnu.org/software/make/manual/html_node/POSIX-Jobserver.html
//! [`push`]: Queue::push
//! [`push_bounded`]: Queue::push_bounded

mod job;
mod job_state;
mod leases;
mod polling;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::mem::DropGuard;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, Scope};
use std::time::{Duration, Instant};
use std::{env, io};

use anyhow::{Context as _, format_err};
use cargo_util::collections::{HashMap, HashSet};
use cargo_util_schemas::manifest::TomlDebugInfo;
use cargo_util_terminal::Shell;
use jobserver::{Acquired, HelperThread};
use semver::Version;
use tracing::{debug, trace};

use super::BuildContext;
use super::BuildRunner;
use super::CompileMode;
use super::DirtyReason;
use super::Unit;
use super::UnitIndex;
use super::custom_build::Severity;
use super::inspection::LockKey;
use super::locking::{Admission, AdmissionProbe, RetryReason, SharedProbe, UnitUses};
use super::timings::SectionTiming;
use super::timings::Timings;
use crate::compiler::descriptive_pkg_name;
use crate::compiler::future_incompat::{self, FutureBreakageItem, FutureIncompatReportPackage};
use crate::context::WarningHandling;
use crate::diagnostics::GlobalDiagnosticStats;
use crate::diagnostics::rules::unused_dependencies;
use crate::resolver::ResolveBehavior;
use crate::shared_storage::build_cache::lease;
use crate::util::CargoResult;
use crate::util::diagnostic_server::{self, DiagnosticPrinter};
use crate::util::errors::AlreadyPrintedError;
use crate::util::flock::UnitAccess;
use crate::util::interning::InternedString;
use crate::util::machine_message::{self, Message as _};
use crate::util::{self, internal, style};
use crate::util::{DependencyQueue, GlobalContext, Progress, ProgressStyle, Queue};
use crate::workspace::{PackageId, TargetKind};

pub use self::job::Freshness;
use self::job::ReadyJob;
pub use self::job::{Job, Work};
pub use self::job_state::JobState;

/// This structure is backed by the `DependencyQueue` type and manages the
/// queueing of compilation steps for each package. Packages enqueue units of
/// work and then later on the entire graph is converted to `DrainState` and
/// executed.
pub struct JobQueue<'gctx> {
    queue: DependencyQueue<Unit, Artifact, Job>,
    counts: HashMap<PackageId, usize>,
    timings: Timings<'gctx>,
}

/// A separate return type prevents `?` from skipping the rest of the drain.
/// All running workers must report completion before the queue can exit.
enum DrainOutcome {
    Complete,
    Retry { reason: RetryReason },
    Failed { error: anyhow::Error },
}

/// This structure is backed by the `DependencyQueue` type and manages the
/// actual compilation step of each package. Packages enqueue units of work and
/// then later on the entire graph is processed and compiled.
///
/// It is created from `JobQueue` when we have fully assembled the crate graph
/// (i.e., all package dependencies are known).
struct DrainState<'gctx> {
    // This is the length of the DependencyQueue when starting out
    total_units: usize,

    queue: DependencyQueue<Unit, Artifact, Job>,
    messages: Arc<Queue<Message>>,
    /// Diagnostic deduplication support.
    diag_dedupe: DiagDedupe<'gctx>,
    /// Count of warnings, used to print a summary after the job succeeds
    warning_count: HashMap<JobId, WarningCount>,
    active: HashMap<JobId, Unit>,
    compiled: HashSet<PackageId>,
    documented: HashSet<PackageId>,
    scraped: HashSet<PackageId>,
    counts: HashMap<PackageId, usize>,
    progress: Progress<'gctx>,
    next_id: u32,
    timings: Timings<'gctx>,

    /// Map from unit index to unit, for looking up dependency information.
    index_to_unit: HashMap<UnitIndex, Unit>,
    /// Outstanding jobs, consumers and finalization reads per unit lock.
    uses: UnitUses,

    /// Tokens that are currently owned by this Cargo, and may be "associated"
    /// with a rustc process. They may also be unused, though if so will be
    /// dropped on the next loop iteration.
    ///
    /// Note that the length of this may be zero, but we will still spawn work,
    /// as we share the implicit token given to this Cargo process with a
    /// single rustc process.
    tokens: Vec<Acquired>,

    /// The list of jobs that we have not yet started executing, but have
    /// retrieved from the `queue`. We eagerly pull jobs off the main queue to
    /// allow us to request jobserver tokens pretty early.
    pending_queue: Vec<Pending>,
    /// Fresh jobs and due shared probes need no jobserver token.
    pending_inline: usize,
    /// Representatives of blocked keys that still need a writer probe.
    pending_write_retries: usize,
    /// Only a dependency completion can add new work after the initial drain.
    queue_changed: bool,
    /// Local waiters wake only on the owning job's terminal event.
    local: HashMap<JobId, Vec<Pending>>,
    external: polling::Waits<Pending>,
    /// A key can change representatives or wait for a worker before its
    /// first lock conflict. Report each blocked key once per attempt.
    reported_waits: HashSet<LockKey>,
    leases: leases::Leases,
    blocked_since: Option<Instant>,
    requests: TokenRequests,
    /// Synchronous replays still have pending messages but use no capacity.
    workers: HashSet<JobId>,
    warning_handling: WarningHandling,
    print: DiagnosticPrinter<'gctx>,

    /// How many jobs we've finished
    finished: usize,
    per_package_future_incompat_reports: Vec<FutureIncompatReportPackage>,

    object_storage_outputs: BTreeSet<String>,
}

/// Stop asking for tokens after an acquisition error. With `--keep-going`
/// independent jobs can still use the implicit slot and any tokens in hand.
enum TokenRequests {
    Active { outstanding: usize },
    Failed,
}

impl TokenRequests {
    fn receive(&mut self, result: io::Result<Acquired>) -> CargoResult<Acquired> {
        let token = result
            .inspect_err(|_| *self = Self::Failed)
            .context("failed to acquire jobserver token")?;
        if let Self::Active { outstanding } = self {
            *outstanding -= 1;
        }
        Ok(token)
    }

    fn request(&mut self, helper: &HelperThread, available: usize, demand: usize) {
        if let Self::Active { outstanding } = self {
            while available + *outstanding < demand {
                trace!("requesting jobserver token");
                helper.request_token();
                *outstanding += 1;
            }
        }
    }
}

/// Count of warnings, used to print a summary after the job succeeds
#[derive(Default, Clone)]
pub struct WarningCount {
    /// total number of warnings
    pub total: usize,
    /// number of lint warnings
    pub lints: usize,
    /// number of warnings that were suppressed because they
    /// were duplicates of a previous warning
    pub duplicates: usize,
    /// number of fixable warnings set to `NotAllowed`
    /// if any errors have been seen for the current
    /// target
    pub fixable: FixableWarnings,
    /// if any errors have been seen for the current
    /// target
    pub supplanted_by_errors: bool,
}

impl WarningCount {
    /// If an error is seen this should be called
    /// to set `fixable` to `NotAllowed`
    fn disallow_fixable(&mut self) {
        self.fixable = FixableWarnings::NotAllowed;
    }

    /// Checks fixable if warnings are allowed
    /// fixable warnings are allowed if no
    /// errors have been seen for the current
    /// target. If an error was seen `fixable`
    /// will be `NotAllowed`.
    fn fixable_allowed(&self) -> bool {
        match &self.fixable {
            FixableWarnings::NotAllowed => false,
            _ => true,
        }
    }
}

/// Used to keep track of how many fixable warnings there are
/// and if fixable warnings are allowed
#[derive(Default, Copy, Clone)]
pub enum FixableWarnings {
    NotAllowed,
    #[default]
    Zero,
    Positive(usize),
}

pub struct ErrorsDuringDrain {
    pub count: usize,
}

struct ErrorToHandle {
    error: anyhow::Error,
    kind: QueueErrorKind,
}

impl ErrorToHandle {
    fn job(error: anyhow::Error) -> Self {
        Self {
            error,
            kind: QueueErrorKind::Job,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueErrorKind {
    /// Repeated failures such as a closed stream need only one diagnostic.
    General,
    /// Report each individual job failure, including setup and admission.
    Job,
    /// Even independent jobs may rely on an input that is no longer protected.
    ProtectionLost,
}

impl<E> From<E> for ErrorToHandle
where
    anyhow::Error: From<E>,
{
    fn from(error: E) -> Self {
        ErrorToHandle {
            error: anyhow::Error::from(error),
            kind: QueueErrorKind::General,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(pub u32);

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Handler for deduplicating diagnostics.
struct DiagDedupe<'gctx> {
    seen: RefCell<HashSet<u64>>,
    gctx: &'gctx GlobalContext,
}

impl<'gctx> DiagDedupe<'gctx> {
    fn new(gctx: &'gctx GlobalContext) -> Self {
        DiagDedupe {
            seen: RefCell::new(HashSet::default()),
            gctx,
        }
    }

    /// Emits a diagnostic message.
    ///
    /// Returns `true` if the message was emitted, or `false` if it was
    /// suppressed for being a duplicate.
    fn emit_diag(&self, diag: &str) -> CargoResult<bool> {
        let h = util::hash_u64(diag);
        if !self.seen.borrow_mut().insert(h) {
            return Ok(false);
        }
        let mut shell = self.gctx.shell();
        shell.print_ansi_stderr(diag.as_bytes())?;
        shell.err().write_all(b"\n")?;
        Ok(true)
    }
}

/// Possible artifacts that can be produced by compilations, used as edge values
/// in the dependency graph.
///
/// As edge values we can have multiple kinds of edges depending on one node,
/// for example some units may only depend on the metadata for an rlib while
/// others depend on the full rlib. This `Artifact` enum is used to distinguish
/// this case and track the progress of compilations as they proceed.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
enum Artifact {
    /// A generic placeholder for "depends on everything run by a step" and
    /// means that we can't start the next compilation until the previous has
    /// finished entirely.
    All,

    /// A node indicating that we only depend on the metadata of a compilation,
    /// but the compilation is typically also producing an rlib. We can start
    /// our step, however, before the full rlib is available.
    Metadata,
}

struct Pending {
    unit: Unit,
    job: Job,
    priority: usize,
    probe: AdmissionProbe,
    wait_role: WaitRole,
    lease_wait: Option<leases::Wait>,
}

/// A retry can move behind a local writer. It still deserves a shared
/// probe when it wakes, but no longer represents the key's other waiters.
#[derive(PartialEq, Eq)]
enum WaitRole {
    Independent,
    Representative,
}

impl Pending {
    fn can_replay(&self) -> bool {
        !self.job.is_dirty()
            || matches!(
                self.probe,
                AdmissionProbe::BusyAtPlanning | AdmissionProbe::Retry
            )
    }

    fn enqueue(self, queue: &mut Vec<Self>) {
        // We pop from the end. A newly due job must not overtake one
        // already waiting with the same priority.
        let index = queue.partition_point(|p| p.priority < self.priority);
        queue.insert(index, self);
    }

    fn is_write_representative(&self) -> bool {
        self.wait_role == WaitRole::Representative && self.probe == AdmissionProbe::WriteOnly
    }
}

// Give worker messages a turn even when many deadlines expire at once.
const PROBES_PER_TURN: usize = 16;
const CONFLICT_GRACE: Duration = Duration::from_secs(1);

enum Message {
    Run(JobId, String),
    Stdout(String),
    Stderr(String),

    // This is for general stderr output from subprocesses
    Diagnostic {
        id: JobId,
        level: String,
        diag: String,
        lint: bool,
        fixable: bool,
    },
    // This handles duplicate output that is suppressed, for showing
    // only a count of duplicate messages instead
    WarningCount {
        id: JobId,
        lint: bool,
        emitted: bool,
        fixable: bool,
    },
    // This is for warnings generated by Cargo's interpretation of the
    // subprocess output, e.g. scrape-examples prints a warning if a
    // unit fails to be scraped
    Warning {
        id: JobId,
        warning: String,
    },

    FixDiagnostic(diagnostic_server::Message),
    Token(io::Result<Acquired>),
    Finish(JobId, Artifact, CargoResult<Option<String>>),
    FutureIncompatReport(JobId, Vec<FutureBreakageItem>),
    SectionTiming(JobId, SectionTiming),
    /// Peak resident set size (in bytes) of a unit's process, for `--timings`.
    PeakMemory(JobId, u64),
    UnusedExterns(JobId, std::collections::BTreeSet<InternedString>),
}

impl<'gctx> JobQueue<'gctx> {
    pub fn new(bcx: &BuildContext<'_, 'gctx>, skipped: usize) -> JobQueue<'gctx> {
        if let Some(sink) = bcx.gctx.cache_observer() {
            sink.send(crate::shared_storage::analysis::Event::Graph {
                worktree: crate::util::short_hash(&bcx.ws.root()),
                jobs: bcx.jobs(),
                skipped,
            });
        }
        JobQueue {
            queue: DependencyQueue::new(),
            counts: HashMap::default(),
            timings: Timings::new(bcx),
        }
    }

    pub fn enqueue(
        &mut self,
        build_runner: &BuildRunner<'_, 'gctx>,
        unit: &Unit,
        job: Job,
    ) -> CargoResult<()> {
        let dependencies = build_runner.scheduled_deps(unit);
        let mut queue_deps = dependencies
            .iter()
            .filter(|dep| {
                // Binaries aren't actually needed to *compile* tests, just to run
                // them, so we don't include this dependency edge in the job graph.
                // But we shouldn't filter out dependencies being scraped for Rustdoc.
                (!dep.unit.target.is_test() && !dep.unit.target.is_bin())
                    || dep.unit.artifact.is_true()
                    || dep.unit.mode.is_doc_scrape()
            })
            .map(|dep| {
                // Handle the case here where our `unit -> dep` dependency may
                // only require the metadata, not the full compilation to
                // finish. Use the tables in `build_runner` to figure out what
                // kind of artifact is associated with this dependency.
                let artifact = if build_runner.only_requires_rmeta(unit, &dep.unit) {
                    Artifact::Metadata
                } else {
                    Artifact::All
                };
                (dep.unit.clone(), artifact)
            })
            .collect::<HashMap<_, _>>();

        // This is somewhat tricky, but we may need to synthesize some
        // dependencies for this target if it requires full upstream
        // compilations to have completed. Because of pipelining, some
        // dependency edges may be `Metadata` due to the above clause (as
        // opposed to everything being `All`). For example consider:
        //
        //    a (binary)
        //    └ b (lib)
        //        └ c (lib)
        //
        // Here the dependency edge from B to C will be `Metadata`, and the
        // dependency edge from A to B will be `All`. For A to be compiled,
        // however, it currently actually needs the full rlib of C. This means
        // that we need to synthesize a dependency edge for the dependency graph
        // from A to C. That's done here.
        //
        // This will walk all dependencies of the current target, and if any of
        // *their* dependencies are `Metadata` then we depend on the `All` of
        // the target as well. This should ensure that edges changed to
        // `Metadata` propagate upwards `All` dependencies to anything that
        // transitively contains the `Metadata` edge.
        if unit.requires_upstream_objects() {
            for dep in dependencies {
                depend_on_deps_of_deps(build_runner, &mut queue_deps, dep.unit.clone());
            }

            fn depend_on_deps_of_deps(
                build_runner: &BuildRunner<'_, '_>,
                deps: &mut HashMap<Unit, Artifact>,
                unit: Unit,
            ) {
                for dep in build_runner.scheduled_deps(&unit) {
                    if deps.insert(dep.unit.clone(), Artifact::All).is_none() {
                        depend_on_deps_of_deps(build_runner, deps, dep.unit.clone());
                    }
                }
            }
        }

        if let Some(sink) = build_runner.bcx.gctx.cache_observer() {
            use crate::shared_storage::analysis::{Dependency, Event, Release};
            let ids = &build_runner.bcx.unit_to_index;
            sink.send(Event::Edges {
                unit: ids[unit].0,
                dependencies: queue_deps
                    .iter()
                    .map(|(dep, artifact)| Dependency {
                        unit: ids[dep].0,
                        release: match artifact {
                            Artifact::Metadata => Release::Metadata,
                            Artifact::All => Release::Finish,
                        },
                    })
                    .collect(),
            });
        }
        // For now we use a fixed placeholder value for the cost of each unit, but
        // in the future this could be used to allow users to provide hints about
        // relative expected costs of units, or this could be automatically set in
        // a smarter way using timing data from a previous compilation.
        self.queue.queue(unit.clone(), job, queue_deps, 100);
        *self.counts.entry(unit.pkg.package_id()).or_insert(0) += 1;
        Ok(())
    }

    /// Finalize the graph once so speculative reads can use the same
    /// priorities as the scheduler, including transitive consumers.
    pub(super) fn finish_planning(&mut self) -> impl Fn(&Unit) -> usize + '_ {
        self.queue.queue_finished();
        |unit| self.queue.priority(unit)
    }

    /// Executes all jobs necessary to build the dependency graph.
    ///
    /// This function will spawn off `config.jobs()` workers to build all of the
    /// necessary dependencies, in order. Freshness is propagated as far as
    /// possible along each dependency chain.
    #[tracing::instrument(skip_all)]
    pub(super) fn execute(
        self,
        build_runner: &mut BuildRunner<'_, '_>,
    ) -> CargoResult<Option<RetryReason>> {
        let progress =
            Progress::with_style("Building", ProgressStyle::Ratio, build_runner.bcx.gctx);
        let state = DrainState {
            total_units: self.queue.len(),
            queue: self.queue,
            // 100 here is somewhat arbitrary. It is a few screenfulls of
            // output, and hopefully at most a few megabytes of memory for
            // typical messages. If you change this, please update the test
            // caching_large_output, too.
            messages: Arc::new(Queue::new(100)),
            diag_dedupe: DiagDedupe::new(build_runner.bcx.gctx),
            warning_count: HashMap::default(),
            active: HashMap::default(),
            compiled: HashSet::default(),
            documented: HashSet::default(),
            scraped: HashSet::default(),
            counts: self.counts,
            progress,
            next_id: 0,
            timings: self.timings,
            index_to_unit: build_runner
                .bcx
                .unit_to_index
                .iter()
                .map(|(unit, &index)| (index, unit.clone()))
                .collect(),
            uses: UnitUses::new(build_runner)?,
            tokens: Vec::new(),
            pending_queue: Vec::new(),
            pending_inline: 0,
            pending_write_retries: 0,
            queue_changed: true,
            local: HashMap::default(),
            external: polling::Waits::new(),
            reported_waits: HashSet::default(),
            leases: leases::Leases::default(),
            blocked_since: None,
            requests: TokenRequests::Active { outstanding: 0 },
            workers: HashSet::default(),
            warning_handling: build_runner.bcx.gctx.warning_handling()?,
            print: DiagnosticPrinter::new(
                build_runner.bcx.gctx,
                &build_runner.bcx.rustc().workspace_wrapper,
            ),
            finished: 0,
            per_package_future_incompat_reports: Vec::new(),
            object_storage_outputs: std::mem::take(&mut build_runner.object_storage_outputs),
        };

        // Create a helper thread for acquiring jobserver tokens
        let messages = state.messages.clone();
        let helper = build_runner
            .jobserver
            .clone()
            .into_helper_thread(move |token| {
                messages.push(Message::Token(token));
            })
            .context("failed to create helper thread for jobserver management")?;

        // Create a helper thread to manage the diagnostics for rustfix if
        // necessary.
        let messages = state.messages.clone();
        // It is important that this uses `push` instead of `push_bounded` for
        // now. If someone wants to fix this to be bounded, the `drop`
        // implementation needs to be changed to avoid possible deadlocks.
        let _diagnostic_server = build_runner
            .bcx
            .build_config
            .rustfix_diagnostic_server
            .borrow_mut()
            .take()
            .map(move |srv| srv.start(move |msg| messages.push(Message::FixDiagnostic(msg))));

        thread::scope(move |scope| {
            // Keep this guard inside the callback so it drops before the scope joins workers.
            let _close = DropGuard::new(state.messages.clone(), |messages| {
                messages.close_bounded();
            });
            match state.drain_the_queue(build_runner, scope, &helper) {
                DrainOutcome::Complete => Ok(None),
                DrainOutcome::Retry { reason } => Ok(Some(reason)),
                DrainOutcome::Failed { error } => Err(error),
            }
        })
    }
}

impl<'gctx> DrainState<'gctx> {
    fn capacity(&self, runner: &BuildRunner<'_, '_>) -> bool {
        self.workers.len() < self.tokens.len() + 1 && self.has_descriptor_capacity(runner)
    }

    /// A collision warning can describe distinct unit locks. Serialize a
    /// replacement with the other writer and any live consumers of its files.
    fn conflicting_job(&self, runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<JobId> {
        if runner.collisions.is_empty() {
            return None;
        }
        let overlaps = |writer: &Unit, reader: &Unit| {
            let Some(paths) = runner.collisions.get(writer) else {
                return false;
            };
            let overlaps_unit = |other: &Unit| {
                runner
                    .collisions
                    .get(other)
                    .is_some_and(|outputs| !paths.is_disjoint(outputs))
            };
            overlaps_unit(reader)
                || runner
                    .unit_deps(reader)
                    .iter()
                    .any(|dep| overlaps_unit(&dep.unit))
        };
        self.active.iter().find_map(|(&id, active)| {
            (overlaps(unit, active) || overlaps(active, unit)).then_some(id)
        })
    }

    /// Admit only as much work as we have capacity for. Deferral consumes
    /// neither a token nor the pending mutation. Settle a failed setup
    /// before admitting another job on the same key.
    fn dispatch<'s>(
        &mut self,
        runner: &mut BuildRunner<'_, '_>,
        helper: &HelperThread,
        scope: &'s Scope<'s, '_>,
    ) -> Result<Option<RetryReason>, ErrorToHandle> {
        if std::mem::take(&mut self.queue_changed) {
            while let Some((unit, job, priority)) = self.queue.dequeue() {
                if job.is_dirty()
                    && let Some(cache) = &runner.unit_cache
                {
                    cache.runnable(runner.bcx.unit_to_index[&unit], priority, unit.mode);
                }
                self.enqueue_ready(
                    runner,
                    Pending {
                        unit,
                        job,
                        priority,
                        probe: AdmissionProbe::Initial,
                        wait_role: WaitRole::Independent,
                        lease_wait: None,
                    },
                );
            }
        }
        if self.leases.deadline().is_some() {
            let now = Instant::now();
            for _ in 0..PROBES_PER_TURN {
                let Some(job) = self.leases.due(now) else {
                    break;
                };
                self.enqueue_ready(runner, job);
            }
        }
        if self.capacity(runner) && !self.external.is_empty() {
            let now = Instant::now();
            let retries = self.external.runnable();
            // Even when the oldest deadlines belong to high-priority jobs,
            // leave room for independent work to make its first attempt.
            let limit = if self.pending_queue.len() > retries {
                PROBES_PER_TURN / 2
            } else {
                PROBES_PER_TURN
            };
            for _ in retries..limit {
                let Some(pending) = self.due(now) else {
                    break;
                };
                self.enqueue_ready(runner, pending);
            }
        }
        let mut misses = 0;
        let mut batch_start = None;
        while misses < PROBES_PER_TURN
            && let Some(mut pending) = self.next_pending(runner)
        {
            let unit = &pending.unit;
            let index = runner.bcx.unit_to_index[unit];
            let id = JobId(self.next_id);
            let dirty = pending.job.is_dirty();
            let mut promoted = false;
            let mut lease = None;
            let admission = if let Some(owner) = self.conflicting_job(runner, unit) {
                trace!(%owner, "waiting for a job with overlapping outputs");
                Ok(Admission::Local(owner))
            } else if dirty {
                match super::fingerprint::Reuse::try_shared(runner, unit, pending.probe) {
                    Ok(SharedProbe::Local(owner)) => Ok(Admission::Local(owner)),
                    Ok(SharedProbe::External) => Ok(Admission::External(UnitAccess::Write)),
                    Ok(SharedProbe::Ready(Some(job))) => {
                        // The probe checked both owners on this thread.
                        // Admission must succeed without another wait.
                        match runner.locks.admit(index, id, UnitAccess::Read) {
                            ready @ Ok(Admission::Ready(None)) => {
                                pending.job = job;
                                promoted = true;
                                ready
                            }
                            Ok(_) => {
                                Err(internal("validated unit could not be admitted for replay"))
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Ok(SharedProbe::Ready(None) | SharedProbe::Unavailable)
                        if self.capacity(runner) =>
                    {
                        // Give another ready command the slot while an actual transfer
                        // is in progress. Never hold a reservation or park a retried job.
                        if pending.probe == AdmissionProbe::Initial
                            && pending.wait_role == WaitRole::Independent
                            && !self.pending_queue.is_empty()
                            && !runner.locks.holds_guard(index)
                            && !runner.locks.must_rebuild(index)
                            && runner
                                .unit_cache
                                .as_ref()
                                .is_some_and(|cache| cache.reading(index))
                        {
                            self.leases.yield_to_reader(pending, index);
                            misses += 1;
                            continue;
                        }
                        match self
                            .leases
                            .probe(runner, &pending, index, self.workers.len())
                        {
                            lease::Probe::Proceed => {}
                            lease::Probe::Owner(file) => lease = Some(file),
                            lease::Probe::Busy(hint) => {
                                self.leases.park(pending, index, hint);
                                misses += 1;
                                continue;
                            }
                        }
                        runner.locks.admit(index, id, UnitAccess::Write)
                    }
                    Ok(SharedProbe::Ready(None)) => {
                        // Only singleton keys can acquire a reader here.
                        // Keep looking for a compatible peer result while
                        // waiting for a worker to try the write lock.
                        let key = runner.locks.keys().unwrap().key(index);
                        let now = *batch_start.get_or_insert_with(Instant::now);
                        trace!("waiting for a worker after a shared unit lock miss");
                        pending.probe = AdmissionProbe::WriteOnly;
                        pending.wait_role = WaitRole::Representative;
                        self.external.defer_writer(key, pending, now);
                        misses += 1;
                        continue;
                    }
                    Ok(SharedProbe::Unavailable) => {
                        // Request a token for the writer. Other due keys can
                        // still replay without one in the rest of this turn.
                        pending.probe = AdmissionProbe::WriteOnly;
                        self.enqueue_ready(runner, pending);
                        misses += 1;
                        continue;
                    }
                    Err(err) => Err(err),
                }
            } else {
                runner.locks.admit(index, id, UnitAccess::Read)
            };
            if pending.wait_role == WaitRole::Representative
                && !matches!(admission, Ok(Admission::External(_)))
            {
                let key = runner.locks.keys().unwrap().key(index);
                let mut siblings = self.external.release(key);
                siblings.reverse();
                if !siblings.is_empty() && matches!(admission, Ok(Admission::Ready(_))) {
                    // The admitted job owns the key. Its siblings cannot
                    // run yet and should not request jobserver tokens.
                    self.local.insert(id, siblings);
                } else {
                    for sibling in siblings {
                        self.enqueue_ready(runner, sibling);
                    }
                }
                pending.wait_role = WaitRole::Independent;
            }
            let reservation = match admission {
                Ok(Admission::Local(owner)) => {
                    if pending.probe == AdmissionProbe::WriteOnly {
                        pending.probe = AdmissionProbe::Retry;
                    }
                    self.local.entry(owner).or_default().push(pending);
                    continue;
                }
                Ok(Admission::External(blocker)) => {
                    misses += 1;
                    let keys = runner.locks.keys().unwrap();
                    let key = keys.key(index);
                    let notice = if self.reported_waits.insert(key) {
                        Self::note_blocking(runner.bcx.gctx, unit, keys.path(key))
                    } else {
                        Ok(())
                    };
                    let activity = if self.workers.is_empty() {
                        polling::Activity::Idle
                    } else {
                        polling::Activity::Working
                    };
                    // Align deadlines within the batch so a wakeup can
                    // service several keys even on fast filesystems.
                    let now = *batch_start.get_or_insert_with(Instant::now);
                    let waiters = self.external.defer(key, blocker, activity, now);
                    pending.probe = AdmissionProbe::Retry;
                    pending.wait_role = WaitRole::Independent;
                    pending.enqueue(waiters);
                    notice?;
                    continue;
                }
                Ok(Admission::Retry(reason)) => return Ok(Some(reason)),
                Err(err) => return Err(ErrorToHandle::job(err)),
                Ok(Admission::Ready(reservation)) => reservation,
            };
            self.next_id = self.next_id.checked_add(1).unwrap();
            self.blocked_since = None;
            self.external.progress();
            let start = (|| {
                if reservation.is_some()
                    && let Some(job) =
                        super::fingerprint::Reuse::try_reuse(runner, unit, UnitAccess::Write)?
                {
                    pending.job = job;
                    promoted = true;
                }
                pending.job.check(runner, index)?;
                if let Some(log) = &mut runner.fingerprint_log
                    && dirty
                {
                    if promoted {
                        log.reused(index);
                    } else {
                        log.command(index);
                    }
                }
                if reservation.is_some()
                    && pending.job.is_dirty()
                    && runner.locks.needs_setup(index)
                {
                    super::fingerprint::prepare_init(runner, unit)?;
                    cargo_util::paths::create_dir_all(&runner.files().out_dir(unit))?;
                }
                let prepared = pending.job.resolve_command(|command| {
                    command.prepare(runner, unit).with_context(|| {
                        let name = descriptive_pkg_name(&unit.pkg.name(), &unit.target, &unit.mode);
                        format!("failed to prepare {name}")
                    })
                })?;
                let reason = prepared.dirty_reason();
                // Overlap token acquisition for ready commands with replay.
                // This turn ends as soon as the cached job finishes.
                if reason.is_none() {
                    self.reserve_tokens(
                        helper,
                        self.worker_demand()
                            .min(runner.locks.worker_limit(self.leases.owners.len())),
                    );
                }
                self.note_working_on(runner.bcx.gctx, runner.bcx.ws.root(), unit, reason)?;
                if reason.is_some() {
                    runner.locks.replacing(index);
                } else if promoted && runner.locks.needs_reference(index) {
                    let storage = super::fingerprint::prepare_fresh_storage(runner, unit)?;
                    if let Some(hash) = storage.hash {
                        runner
                            .locks
                            .reused(index, hash, &mut self.object_storage_outputs);
                    }
                }
                let job = prepared.admit(reservation)?;
                self.run(
                    id,
                    unit,
                    job,
                    runner,
                    scope,
                    pending.lease_wait.map(|wait| wait.start),
                )
            })();
            if let Err(error) = start {
                self.active.remove(&id);
                self.workers.remove(&id);
                self.wake_local(runner, id);
                let mut result = Err(error);
                runner
                    .locks
                    .settle(index, id, &mut result, &mut self.object_storage_outputs)?;
                return result.map(|_| None).map_err(ErrorToHandle::job);
            }
            // The worker publishes the local cache index before sending
            // its terminal event. A metadata event must not release ownership.
            if let Some(file) = lease {
                assert!(self.leases.owners.insert(id, file).is_none());
            }
            // Replay prints diagnostics inline. Process its warning counts
            // and terminal message before printing the next unit's output.
            if !dirty || promoted {
                break;
            }
        }
        Ok(None)
    }

    fn due(&mut self, now: Instant) -> Option<Pending> {
        let mut job = self.external.pop_due(now)?;
        job.probe = AdmissionProbe::Retry;
        job.wait_role = WaitRole::Representative;
        Some(job)
    }

    fn enqueue_ready(&mut self, runner: &BuildRunner<'_, '_>, mut pending: Pending) {
        if pending.wait_role == WaitRole::Independent
            && pending.job.is_dirty()
            && let Some(keys) = runner.locks.keys()
        {
            let index = runner.bcx.unit_to_index[&pending.unit];
            let key = keys.key(index);
            if keys.members(key).len() > 1 {
                // A group can use only one worker. Count it once, even
                // before any member has a slot to try the writer lock.
                if let Some(waiters) = self.external.jobs(key) {
                    pending.enqueue(waiters);
                    return;
                }
                self.external.reserve(key);
                pending.wait_role = WaitRole::Representative;
            } else if pending.probe == AdmissionProbe::Initial
                && runner.locks.is_busy(index)
                && runner.reuse.is_candidate(index)
            {
                pending.probe = AdmissionProbe::BusyAtPlanning;
            }
        }
        self.pending_inline += usize::from(pending.can_replay());
        self.pending_write_retries += usize::from(pending.is_write_representative());
        if self.external.is_empty() {
            // Preserve ordinary dequeue order and append equal-priority jobs.
            let index = self
                .pending_queue
                .partition_point(|p| p.priority <= pending.priority);
            self.pending_queue.insert(index, pending);
        } else {
            pending.enqueue(&mut self.pending_queue);
        }
    }

    fn handle_event(
        &mut self,
        build_runner: &mut BuildRunner<'_, '_>,
        event: Message,
    ) -> Result<(), ErrorToHandle> {
        let warning_handling = self.warning_handling;
        match event {
            Message::Run(id, cmd) => {
                build_runner
                    .bcx
                    .gctx
                    .shell()
                    .verbose(|c| c.status("Running", &cmd))?;
                self.timings
                    .unit_start(build_runner, id, self.active[&id].clone());
            }
            Message::Stdout(out) => {
                writeln!(build_runner.bcx.gctx.shell().out(), "{}", out)?;
            }
            Message::Stderr(err) => {
                let mut shell = build_runner.bcx.gctx.shell();
                shell.print_ansi_stderr(err.as_bytes())?;
                shell.err().write_all(b"\n")?;
            }
            Message::Diagnostic {
                id,
                level,
                diag,
                lint,
                fixable,
            } => {
                let emitted = self.diag_dedupe.emit_diag(&diag)?;
                if level == "warning" {
                    self.bump_warning_count(id, lint, emitted, fixable);
                }
                if level == "error" {
                    let count = self.warning_count.entry(id).or_default();
                    // If there is an error, the `cargo fix` message should not show
                    count.disallow_fixable();
                    // If there is an error, the default summary should be shown
                    count.supplanted_by_errors = true;
                }
            }
            Message::Warning { id, warning } => {
                build_runner.bcx.gctx.shell().warn(warning)?;
                let lint = false;
                let emitted = true;
                let fixable = false;
                self.bump_warning_count(id, lint, emitted, fixable);
            }
            Message::WarningCount {
                id,
                lint,
                emitted,
                fixable,
            } => {
                self.bump_warning_count(id, lint, emitted, fixable);
            }
            Message::FixDiagnostic(msg) => {
                self.print.print(&msg)?;
            }
            Message::Finish(id, artifact, mut result) => {
                let mut published = None;
                let unit = match artifact {
                    // If `id` has completely finished we remove it
                    // from the `active` map ...
                    Artifact::All => {
                        trace!("end: {:?}", id);
                        let unit = self.active.remove(&id).ok_or_else(|| {
                            internal(format!("unexpected completion for inactive job {id}"))
                        })?;
                        self.finished += 1;
                        self.workers.remove(&id);
                        self.leases.owners.remove(&id);
                        self.wake_local(build_runner, id);
                        self.blocked_since = None;
                        self.external.progress();
                        let index = build_runner.bcx.unit_to_index[&unit];
                        build_runner.locks.settle(
                            index,
                            id,
                            &mut result,
                            &mut self.object_storage_outputs,
                        )?;
                        if result.is_ok() {
                            super::fingerprint::Reuse::complete(
                                build_runner,
                                &unit,
                                &self.index_to_unit,
                            )?;
                            published = Some(index);
                        }
                        // An error could add an entry for a `Unit`
                        // with 0 warnings but having fixable
                        // warnings be disallowed
                        let count = self
                            .warning_count
                            .get(&id)
                            .filter(|count| 0 < count.total)
                            .cloned();
                        if let Some(count) = count {
                            let denied_warnings =
                                warning_handling == WarningHandling::Deny && 0 < count.lints;
                            self.report_warning_count(
                                build_runner,
                                &unit,
                                &count,
                                &build_runner.bcx.rustc().workspace_wrapper,
                                denied_warnings,
                            );
                            let stop_on_warnings = denied_warnings
                                && !build_runner.bcx.build_config.keep_going
                                && !count.supplanted_by_errors;
                            if stop_on_warnings {
                                result = Err(anyhow::format_err!(
                                    "warnings are denied by `build.warnings` configuration"
                                ))
                            }
                        }
                        unit
                    }
                    // ... otherwise if it hasn't finished we leave it
                    // in there as we'll get another `Finish` later on.
                    Artifact::Metadata => {
                        trace!("end (meta): {:?}", id);
                        let unit = self.active.get(&id).ok_or_else(|| {
                            internal(format!("unexpected metadata for inactive job {id}"))
                        })?;
                        if build_runner.rmeta_required(unit) {
                            build_runner
                                .locks
                                .expose(build_runner.bcx.unit_to_index[unit]);
                        }
                        unit.clone()
                    }
                };
                debug!("end ({:?}): {:?}", unit, result);
                if result.is_ok() {
                    if let Some(index) = published
                        && let Some(cache) = &build_runner.unit_cache
                    {
                        cache.completed(index);
                    }
                    self.finish(id, &unit, artifact, build_runner)?;
                }
                if let Some(index) = published {
                    // Release unused writers before considering a downgrade.
                    // A denied warning prevents release but the completed
                    // publication can still be shared.
                    if result.is_ok() {
                        self.uses.complete(build_runner, &self.index_to_unit, index);
                    }
                    build_runner
                        .locks
                        .share_completed(index)
                        .map_err(|error| ErrorToHandle {
                            error,
                            kind: QueueErrorKind::ProtectionLost,
                        })?;
                }
                match result {
                    Ok(_) => {}
                    Err(_) if build_runner.bcx.unit_can_fail_for_docscraping(&unit) => {
                        build_runner
                            .failed_scrape_units
                            .lock()
                            .unwrap()
                            .insert(build_runner.files().metadata(&unit).unit_id());
                        self.queue_changed |= !self.queue.finish(&unit, &artifact).is_empty();
                    }
                    Err(error) => {
                        let show_warnings = true;
                        self.emit_log_messages(&unit, build_runner, show_warnings)?;
                        self.back_compat_notice(build_runner, &unit)?;
                        return Err(ErrorToHandle::job(error));
                    }
                }
            }
            Message::FutureIncompatReport(id, items) => {
                let unit = &self.active[&id];
                let package_id = unit.pkg.package_id();
                let is_local = unit.is_local();
                self.per_package_future_incompat_reports
                    .push(FutureIncompatReportPackage {
                        package_id,
                        is_local,
                        items,
                    });
            }
            Message::UnusedExterns(id, unused_externs) => {
                let unit = &self.active[&id];
                build_runner
                    .unused_dep_state
                    .record_unused_externs_for_unit(unit, unused_externs);
            }
            Message::Token(acquired_token) => {
                self.tokens.push(self.requests.receive(acquired_token)?);
            }
            Message::SectionTiming(id, section) => {
                self.timings.unit_section_timing(build_runner, id, &section);
            }
            Message::PeakMemory(id, bytes) => {
                self.timings.unit_peak_memory(build_runner, id, bytes);
            }
        }

        Ok(())
    }

    /// Drain worker traffic through the last terminal message, even when a
    /// retry has been requested. Unfinished branches keep their guards.
    fn drain_the_queue<'s>(
        mut self,
        build_runner: &mut BuildRunner<'_, '_>,
        scope: &'s Scope<'s, '_>,
        helper: &HelperThread,
    ) -> DrainOutcome {
        trace!("queue: {:#?}", self.queue);
        let mut errors = ErrorsDuringDrain { count: 0 };
        let mut keep_going = build_runner.bcx.build_config.keep_going;
        let mut retry = None;
        let cache = build_runner.unit_cache.clone();
        let abandon = || {
            if let Some(cache) = &cache {
                cache.abandon_attempt();
            }
        };
        let mut events = Vec::new();
        let mut progress_started = false;
        let mut reported_limit = false;
        // Even on error or retry, drain the running jobs before returning.
        // Their terminal events settle the unit locks held by the scheduler.
        loop {
            events.extend(self.messages.try_pop_all());
            for event in events.drain(..) {
                if let Err(err) = self.handle_event(build_runner, event) {
                    if err.error.is::<super::custom_build::GeneratorChanged>() {
                        abandon();
                        retry.get_or_insert(RetryReason::GeneratorChanged);
                        continue;
                    }
                    if err.kind == QueueErrorKind::ProtectionLost {
                        keep_going = false;
                    }
                    self.handle_error(&mut build_runner.bcx.gctx.shell(), &mut errors, err);
                }
            }

            let running = retry.is_none() && (errors.count == 0 || keep_going);
            if running {
                match self.dispatch(build_runner, helper, scope) {
                    Ok(Some(reason)) => {
                        abandon();
                        retry = Some(reason);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.handle_error(&mut build_runner.bcx.gctx.shell(), &mut errors, error);
                        // A failed admission may leave independent work ready
                        // even if no worker is available to send a message.
                        continue;
                    }
                }
            }
            if self.active.len() > self.workers.len() {
                // Synchronous replay has already queued its terminal event.
                continue;
            }
            // A slow pass over contended locks can leave the next batch
            // due immediately. Give other jobserver clients a chance to
            // use spare tokens before starting another batch.
            let workers = self.workers.len();
            self.tokens.truncate(workers.saturating_sub(1));
            // A short wait or a stream of events can turn the queue over
            // much faster than the terminal needs to be updated.
            self.timings.record_cpu();
            if !self.active.is_empty()
                && self.progress.is_enabled()
                && (!progress_started || self.progress.update_allowed())
            {
                self.tick_progress();
                progress_started = true;
            }
            let admitting = running && retry.is_none();
            if !admitting {
                self.leases.cancel_waits();
            }
            if admitting
                && !self.pending_queue.is_empty()
                && (self.capacity(build_runner)
                    || (self.pending_inline != 0 && self.has_descriptor_capacity(build_runner)))
            {
                // The last batch exhausted its probe budget. Process messages
                // before the remaining ready work. A shared probe can
                // still succeed without a jobserver token.
                continue;
            }
            if self.active.is_empty() {
                if !admitting || (self.external.is_empty() && self.leases.deadline().is_none()) {
                    break;
                }
                // Only current blockers can form a cycle. A reader that
                // gave way to a slow writer no longer counts against it.
                if !self.external.is_empty()
                    && (build_runner.locks.holds_writer() || self.external.has_readers())
                {
                    let now = Instant::now();
                    if now.duration_since(*self.blocked_since.get_or_insert(now)) >= CONFLICT_GRACE
                    {
                        // Check each key once more before escalating, still
                        // yielding to messages between batches.
                        if let Some(key) = self.external.conflict() {
                            let keys = build_runner.locks.keys().unwrap();
                            abandon();
                            retry = Some(RetryReason::Conflict(keys.path(key).to_owned()));
                            break;
                        }
                        continue;
                    }
                } else {
                    self.blocked_since = None;
                    self.external.progress();
                }
            }

            if admitting
                && self.capacity(build_runner)
                && (self.external.has_writers()
                    || self
                        .external
                        .deadline()
                        .is_some_and(|tick| tick <= Instant::now()))
            {
                // More due jobs can use the implicit slot after messages.
                continue;
            }
            let demand = if admitting {
                let ready = self.worker_demand();
                let limit = build_runner.locks.worker_limit(self.leases.owners.len());
                // Lending a vacant guard slot can put the current limit
                // below the number of jobs already running. Only report
                // the limit if it prevents starting another ready job.
                let wanted = ready.min(build_runner.bcx.jobs() as usize);
                if !reported_limit && workers < wanted && limit < wanted {
                    reported_limit = true;
                    let gctx = build_runner.bcx.gctx;
                    let result = gctx.shell().verbose(|shell| {
                        shell.status("Limiting", "parallel jobs due to the file descriptor limit")
                    });
                    if let Err(error) = result {
                        self.handle_error(&mut gctx.shell(), &mut errors, error);
                        continue;
                    }
                }
                ready.min(limit)
            } else {
                workers
            };
            self.reserve_tokens(helper, demand);
            let heartbeat = Duration::from_millis(500);
            let timeout = if admitting && self.has_descriptor_capacity(build_runner) {
                self.external
                    .deadline()
                    .into_iter()
                    .chain(self.leases.deadline())
                    .min()
                    .map_or(heartbeat, |tick| {
                        tick.saturating_duration_since(Instant::now())
                            .min(heartbeat)
                    })
            } else {
                heartbeat
            };
            if let Some(event) = self.messages.pop(timeout) {
                events.push(event);
            }
        }
        debug_assert!(self.leases.owners.is_empty());
        self.progress.clear();
        if let Some(reason) = retry {
            // A conflict can request recovery directly from the idle path.
            self.leases.cancel_waits();
            // Account for any denied warnings before the retry. A peer can
            // replace the cached diagnostics, so replay may miss them.
            if errors.count == 0
                && self.warning_handling == WarningHandling::Deny
                && build_runner.compilation.lint_warning_count > 0
            {
                self.handle_error(
                    &mut build_runner.bcx.gctx.shell(),
                    &mut errors,
                    format_err!("warnings are denied by `build.warnings` configuration"),
                );
            }
            if errors.count == 0 {
                return DrainOutcome::Retry { reason };
            }
            let _ = build_runner
                .bcx
                .gctx
                .shell()
                .warn(format!("unfinished work due to {reason}"));
        }
        if errors.count == 0
            && (!self.queue.is_empty()
                || !self.pending_queue.is_empty()
                || !self.local.is_empty()
                || self.leases.deadline().is_some()
                || !self.external.is_empty())
        {
            debug!("queue: {:#?}", self.queue);
            self.handle_error(
                &mut build_runner.bcx.gctx.shell(),
                &mut errors,
                internal("finished with jobs still left in the queue"),
            );
        }

        let mut global_stats = GlobalDiagnosticStats::new();
        drop(unused_dependencies::lint_build_results(
            build_runner,
            &mut global_stats,
        ));
        errors.count += global_stats.error_count();
        build_runner.compilation.lint_warning_count += global_stats.lint_warning_count();

        // Finalization runs outside the jobs. Report its failure in the
        // build result and return the original error to the caller.
        let failure = errors.to_error().or_else(|| build_runner.finalize().err());

        let profile_name = build_runner.bcx.build_config.requested_profile;
        // NOTE: this may be a bit inaccurate, since this may not display the
        // profile for what was actually built. Profile overrides can change
        // these settings, and in some cases different targets are built with
        // different profiles. To be accurate, it would need to collect a
        // list of Units built, and maybe display a list of the different
        // profiles used. However, to keep it simple and compatible with old
        // behavior, we just display what the base profile is.
        let profile = build_runner.bcx.profiles.base_profile();
        let mut opt_type = String::from(if profile.opt_level.as_str() == "0" {
            "unoptimized"
        } else {
            "optimized"
        });
        opt_type += match profile.debuginfo.into_inner() {
            TomlDebugInfo::Full => " + full debuginfo",
            TomlDebugInfo::Limited
            | TomlDebugInfo::LineTablesOnly
            | TomlDebugInfo::LineDirectivesOnly => " + partial debuginfo",
            TomlDebugInfo::None => "",
        };

        if let Some(log) = &mut build_runner.fingerprint_log {
            log.finish();
        }
        let time_elapsed = util::elapsed(build_runner.bcx.gctx.invocation_instant().elapsed());
        if let Err(e) = self
            .timings
            .finished(build_runner, &failure)
            .context("failed to render timing report")
        {
            self.handle_error(&mut build_runner.bcx.gctx.shell(), &mut errors, e);
        }
        let success = failure.is_none() && errors.count == 0;
        if success
            && self.queue.is_empty()
            && self.pending_queue.is_empty()
            && let Some(storage) = build_runner.files().shared_storage()
        {
            if let Err(err) = storage.save_build_outputs(&self.object_storage_outputs) {
                debug!(?err, "failed to save object storage outputs");
            }
        }
        if build_runner.bcx.build_config.emit_json() {
            let mut shell = build_runner.bcx.gctx.shell();
            let msg = machine_message::BuildFinished { success }.to_json_string();
            if let Err(e) = writeln!(shell.out(), "{}", msg) {
                self.handle_error(&mut shell, &mut errors, e);
            }
        }

        if let Some(error) = failure.or_else(|| errors.to_error()) {
            DrainOutcome::Failed { error }
        } else {
            let profile_link = build_runner.bcx.gctx.shell().err_hyperlink(
                "https://doc.rust-lang.org/cargo/reference/profiles.html#default-profiles",
            );
            let message = format!(
                "{profile_link}`{profile_name}` profile [{opt_type}]{profile_link:#} target(s) in {time_elapsed}",
            );
            // It doesn't really matter if this fails.
            let _ = build_runner.bcx.gctx.shell().status("Finished", message);
            future_incompat::save_and_display_report(
                build_runner.bcx,
                &self.per_package_future_incompat_reports,
            );

            DrainOutcome::Complete
        }
    }

    fn handle_error(
        &mut self,
        shell: &mut Shell,
        err_state: &mut ErrorsDuringDrain,
        new_err: impl Into<ErrorToHandle>,
    ) {
        let new_err = new_err.into();
        if new_err.kind != QueueErrorKind::General || err_state.count == 0 {
            crate::display_error(&new_err.error, shell);
            if err_state.count == 0 && !self.active.is_empty() {
                self.progress.indicate_error();
                let _ = shell.warn("build failed, waiting for other jobs to finish...");
            }
            err_state.count += 1;
        } else {
            tracing::warn!("{:?}", new_err.error);
        }
    }

    fn tick_progress(&mut self) {
        let active_names = self
            .active
            .values()
            .map(|u| self.name_for_progress(u))
            .collect::<Vec<_>>();
        let _ = self.progress.tick_now(
            self.finished,
            self.total_units,
            &format!(": {}", active_names.join(", ")),
        );
    }

    fn name_for_progress(&self, unit: &Unit) -> String {
        let pkg_name = unit.pkg.name();
        let target_name = unit.target.name();
        match unit.mode {
            CompileMode::Doc { .. } => format!("{}(doc)", pkg_name),
            CompileMode::RunCustomBuild => format!("{}(build)", pkg_name),
            CompileMode::Test | CompileMode::Check { test: true } => match unit.target.kind() {
                TargetKind::Lib(_) => format!("{}(test)", target_name),
                TargetKind::CustomBuild => panic!("cannot test build script"),
                TargetKind::Bin => format!("{}(bin test)", target_name),
                TargetKind::Test => format!("{}(test)", target_name),
                TargetKind::Bench => format!("{}(bench)", target_name),
                TargetKind::ExampleBin | TargetKind::ExampleLib(_) => {
                    format!("{}(example test)", target_name)
                }
            },
            _ => match unit.target.kind() {
                TargetKind::Lib(_) => pkg_name.to_string(),
                TargetKind::CustomBuild => format!("{}(build.rs)", pkg_name),
                TargetKind::Bin => format!("{}(bin)", target_name),
                TargetKind::Test => format!("{}(test)", target_name),
                TargetKind::Bench => format!("{}(bench)", target_name),
                TargetKind::ExampleBin | TargetKind::ExampleLib(_) => {
                    format!("{}(example)", target_name)
                }
            },
        }
    }

    /// Executes a job.
    ///
    /// Fresh jobs block until finished (which should be very fast!), Dirty
    /// jobs will spawn a thread in the background and return immediately.
    fn run<'s>(
        &mut self,
        id: JobId,
        unit: &Unit,
        job: ReadyJob,
        build_runner: &BuildRunner<'_, '_>,
        scope: &'s Scope<'s, '_>,
        lease_start: Option<std::time::Instant>,
    ) -> CargoResult<()> {
        debug!("start {}: {:?}", id, unit);
        assert!(self.active.insert(id, unit.clone()).is_none());
        let messages = self.messages.clone();
        let build = matches!(job, ReadyJob::Build { .. });
        let rmeta_required = build_runner.rmeta_required(unit);
        let warning_handling = self.warning_handling;
        let measurement = crate::shared_storage::build_cache::report::Measurement::start(
            build_runner,
            unit,
            lease_start,
        );
        let doit = move |diag_dedupe| {
            let mut state =
                JobState::new(id, messages, diag_dedupe, rmeta_required, warning_handling);
            state.measurement = measurement;
            state.run_to_finish(job);
        };
        if build {
            self.workers.insert(id);
            thread::Builder::new()
                .spawn_scoped(scope, move || doit(None))
                .context("failed to spawn build worker")?;
        } else {
            doit(Some(&self.diag_dedupe));
        }
        Ok(())
    }

    fn emit_log_messages(
        &self,
        unit: &Unit,
        build_runner: &mut BuildRunner<'_, '_>,
        show_warnings: bool,
    ) -> CargoResult<()> {
        let outputs = build_runner.build_script_outputs.lock().unwrap();
        let Some(metadata_vec) = build_runner.find_build_script_metadatas(unit) else {
            return Ok(());
        };
        let bcx = &mut build_runner.bcx;
        for metadata in metadata_vec {
            if let Some(output) = outputs.get(metadata) {
                if !output.log_messages.is_empty()
                    && (show_warnings
                        || output
                            .log_messages
                            .iter()
                            .any(|(severity, _)| *severity == Severity::Error))
                {
                    let msg_with_package =
                        |msg: &str| format!("{}@{}: {}", unit.pkg.name(), unit.pkg.version(), msg);

                    for (severity, message) in output.log_messages.iter() {
                        match severity {
                            Severity::Error => {
                                bcx.gctx.shell().error(msg_with_package(message))?;
                            }
                            Severity::Warning => {
                                bcx.gctx.shell().warn(msg_with_package(message))?;
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn bump_warning_count(&mut self, id: JobId, lint: bool, emitted: bool, fixable: bool) {
        let count = self.warning_count.entry(id).or_default();
        count.total += 1;
        if lint {
            let unit = self.active.get(&id).unwrap();
            // If this is an upstream dep but we *do* want warnings, make sure that they
            // don't fail compilation.
            if unit.is_local() {
                count.lints += 1;
            }
        }
        if !emitted {
            count.duplicates += 1;
        // Don't add to fixable if it's already been emitted
        } else if fixable {
            // Do not add anything to the fixable warning count if
            // is `NotAllowed` since that indicates there was an
            // error while building this `Unit`
            if count.fixable_allowed() {
                count.fixable = match count.fixable {
                    FixableWarnings::NotAllowed => FixableWarnings::NotAllowed,
                    FixableWarnings::Zero => FixableWarnings::Positive(1),
                    FixableWarnings::Positive(fixable) => FixableWarnings::Positive(fixable + 1),
                };
            }
        }
    }

    /// Displays a final report of the warnings emitted by a particular job.
    fn report_warning_count(
        &mut self,
        runner: &mut BuildRunner<'_, '_>,
        unit: &Unit,
        count: &WarningCount,
        rustc_workspace_wrapper: &Option<PathBuf>,
        denied_warnings: bool,
    ) {
        let gctx = runner.bcx.gctx;
        runner.compilation.lint_warning_count += count.lints;
        let mut message = descriptive_pkg_name(&unit.pkg.name(), &unit.target, &unit.mode);
        message.push_str(" generated ");
        match count.total {
            1 => message.push_str("1 warning"),
            n => {
                let _ = write!(message, "{} warnings", n);
            }
        };
        match count.duplicates {
            0 => {}
            1 => message.push_str(" (1 duplicate)"),
            n => {
                let _ = write!(message, " ({} duplicates)", n);
            }
        }
        // Only show the `cargo fix` message if its a local `Unit`
        if unit.is_local() {
            // Do not show this if there are any errors or no fixable warnings
            if let FixableWarnings::Positive(fixable) = count.fixable {
                // `cargo fix` doesn't have an option for custom builds or rustdoc
                if !unit.target.is_custom_build()
                    && !unit.mode.is_doc()
                    && !unit.mode.is_doc_scrape()
                {
                    // To make sure the correct command is shown for `clippy` we
                    // check if `RUSTC_WORKSPACE_WRAPPER` is set and pointing towards
                    // `clippy-driver`.
                    let clippy = std::ffi::OsStr::new("clippy-driver");
                    let is_clippy = rustc_workspace_wrapper.as_ref().and_then(|x| x.file_stem())
                        == Some(clippy);

                    let command = if is_clippy {
                        "cargo clippy --fix"
                    } else {
                        "cargo fix"
                    };

                    let mut args =
                        format!("{} -p {}", unit.target.description_named(), unit.pkg.name());
                    if unit.mode.is_rustc_test()
                        && !(unit.target.is_test() || unit.target.is_bench())
                    {
                        args.push_str(" --tests");
                    }
                    let mut suggestions = format!("{} suggestion", fixable);
                    if fixable > 1 {
                        suggestions.push_str("s")
                    }

                    #[expect(clippy::disallowed_methods, reason = "consistency with clippy")]
                    let _ = write!(
                        message,
                        " (run `{command} --{args}{}` to apply {suggestions})",
                        if let Some(cli_lints_os) = env::var_os("CLIPPY_ARGS")
                            && let Ok(cli_lints) = cli_lints_os.into_string()
                            && is_clippy
                        {
                            // Clippy can take lints through the CLI, each lint flag is separated by "__CLIPPY_HACKERY__".
                            let cli_lints = cli_lints.replace("__CLIPPY_HACKERY__", " ");
                            let cli_lints = cli_lints.trim_ascii_end(); // Remove that last space left by __CLIPPY_HACKERY__
                            format!(" -- {cli_lints}")
                        } else {
                            "".to_owned()
                        }
                    );
                }
            }
        }
        // Errors are ignored here because it is tricky to handle them
        // correctly, and they aren't important.
        let _ = if denied_warnings {
            gctx.shell().error(message)
        } else {
            gctx.shell().warn(message)
        };
    }

    fn finish(
        &mut self,
        id: JobId,
        unit: &Unit,
        artifact: Artifact,
        build_runner: &mut BuildRunner<'_, '_>,
    ) -> CargoResult<()> {
        if unit.mode.is_run_custom_build() {
            self.emit_log_messages(
                unit,
                build_runner,
                unit.show_warnings(build_runner.bcx.gctx),
            )?;
        }
        let unblocked = self.queue.finish(unit, &artifact);
        self.queue_changed |= !unblocked.is_empty();
        match artifact {
            Artifact::All => self.timings.unit_finished(build_runner, id, unblocked),
            Artifact::Metadata => self
                .timings
                .unit_rmeta_finished(build_runner, id, unblocked),
        }
        Ok(())
    }

    fn has_descriptor_capacity(&self, runner: &BuildRunner<'_, '_>) -> bool {
        self.workers.len() < runner.locks.worker_limit(self.leases.owners.len())
    }

    fn next_pending(&mut self, runner: &BuildRunner<'_, '_>) -> Option<Pending> {
        let pending = if self.capacity(runner) {
            let Some(pending) = self.pending_queue.pop() else {
                return self.external.pop_writer();
            };
            pending
        } else {
            // Even a synchronous hit retains the guard acquired by the probe.
            let can_probe = self.has_descriptor_capacity(runner);
            if self.pending_inline != 0
                && let Some(i) = self.pending_queue.iter().rposition(|p| {
                    if can_probe {
                        p.can_replay()
                    } else {
                        !p.job.is_dirty()
                    }
                })
            {
                self.pending_queue.remove(i)
            } else if can_probe && !self.external.is_empty() {
                return self.due(Instant::now());
            } else {
                return None;
            }
        };
        self.pending_inline -= usize::from(pending.can_replay());
        self.pending_write_retries -= usize::from(pending.is_write_representative());
        Some(pending)
    }

    fn note_blocking(gctx: &GlobalContext, unit: &Unit, path: &Path) -> CargoResult<()> {
        let name = unit.pkg.name();
        let msg = if gctx.extra_verbose() {
            format!("waiting for unit lock on {name} ({})", path.display())
        } else {
            format!("waiting for unit lock on {name}")
        };
        gctx.shell()
            .status_with_color("Blocking", &msg, &style::NOTE)?;
        Ok(())
    }

    // This isn't super trivial because we don't want to print loads and
    // loads of information to the console, but we also want to produce a
    // faithful representation of what's happening. This is somewhat nuanced
    // as a package can start compiling *very* early on because of custom
    // build commands and such.
    //
    // In general, we try to print "Compiling" for the first nontrivial task
    // run for a package, regardless of when that is. We then don't print
    // out any more information for a package after we've printed it once.
    fn note_working_on(
        &mut self,
        gctx: &GlobalContext,
        ws_root: &Path,
        unit: &Unit,
        dirty_reason: Option<&DirtyReason>,
    ) -> CargoResult<()> {
        // A package is fresh only if every target reached this point.
        // Leave failed admissions outstanding when continuing other jobs.
        *self.counts.get_mut(&unit.pkg.package_id()).unwrap() -= 1;
        if (self.compiled.contains(&unit.pkg.package_id())
            && !unit.mode.is_doc()
            && !unit.mode.is_doc_scrape())
            || (self.documented.contains(&unit.pkg.package_id()) && unit.mode.is_doc())
            || (self.scraped.contains(&unit.pkg.package_id()) && unit.mode.is_doc_scrape())
        {
            return Ok(());
        }

        match dirty_reason {
            // Any dirty stage which runs at least one command gets printed as
            // being a compiled package.
            Some(dirty_reason) => {
                if !dirty_reason.is_fresh_build() {
                    gctx.shell().verbose(|shell| {
                        dirty_reason.present_to(shell, unit, ws_root, &self.index_to_unit)
                    })?;
                }

                if unit.mode.is_doc() {
                    self.documented.insert(unit.pkg.package_id());
                    gctx.shell().status("Documenting", &unit.pkg)?;
                } else if unit.mode.is_doc_test() {
                    // Skip doc test.
                } else if unit.mode.is_doc_scrape() {
                    self.scraped.insert(unit.pkg.package_id());
                    gctx.shell().status("Scraping", &unit.pkg)?;
                } else {
                    self.compiled.insert(unit.pkg.package_id());
                    if unit.mode.is_check() {
                        gctx.shell().status("Checking", &unit.pkg)?;
                    } else {
                        gctx.shell().status("Compiling", &unit.pkg)?;
                    }
                }
            }
            None => {
                // If doc test are last, only print "Fresh" if nothing has been printed.
                if self.counts[&unit.pkg.package_id()] == 0
                    && !(unit.mode.is_doc_test() && self.compiled.contains(&unit.pkg.package_id()))
                {
                    self.compiled.insert(unit.pkg.package_id());
                    gctx.shell().verbose(|c| c.status("Fresh", &unit.pkg))?;
                }
            }
        }
        Ok(())
    }

    fn back_compat_notice(
        &self,
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> CargoResult<()> {
        if unit.pkg.name() != "diesel"
            || unit.pkg.version() >= &Version::new(1, 4, 8)
            || build_runner.bcx.ws.resolve_behavior() == ResolveBehavior::V1
            || !unit.pkg.package_id().source_id().is_registry()
            || !unit.features.is_empty()
        {
            return Ok(());
        }
        if !build_runner
            .bcx
            .unit_graph
            .keys()
            .any(|unit| unit.pkg.name() == "diesel" && !unit.features.is_empty())
        {
            return Ok(());
        }
        build_runner.bcx.gctx.shell().note(
            "\
This error may be due to an interaction between diesel and Cargo's new
feature resolver. Try updating to diesel 1.4.8 to fix this error.
",
        )?;
        Ok(())
    }

    fn wake_local(&mut self, runner: &BuildRunner<'_, '_>, id: JobId) {
        if let Some(waiters) = self.local.remove(&id) {
            for pending in waiters {
                self.enqueue_ready(runner, pending);
            }
        }
    }

    fn reserve_tokens(&mut self, helper: &HelperThread, demand: usize) {
        // Already running jobs still own their slots if the limit falls.
        self.tokens
            .truncate(demand.max(self.workers.len()).saturating_sub(1));
        self.requests.request(helper, self.tokens.len() + 1, demand);
    }

    fn worker_demand(&self) -> usize {
        // One token can probe a batch of blocked keys. A busy
        // key consumes no slot.
        self.workers.len() + self.pending_queue.len()
            - self.pending_inline
            - self.pending_write_retries
            + usize::from(self.pending_write_retries != 0 || self.external.has_writers())
    }
}

impl ErrorsDuringDrain {
    fn to_error(&self) -> Option<anyhow::Error> {
        let error = match self.count {
            0 => return None,
            1 => format_err!("1 job failed"),
            n => format_err!("{} jobs failed", n),
        };
        // The queue already displayed the individual diagnostics.
        Some(AlreadyPrintedError::new(error).into())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::compiler::fingerprint::{TestUnit, TestUnitOutputs};
    use crate::compiler::shared_storage::SharedStorage;

    #[track_caller]
    fn assert_failed_without_storage_output(messages: &[Message], expected_error: &str) {
        match messages {
            [Message::Finish(_, Artifact::All, Err(err))] => {
                assert_eq!(err.to_string(), expected_error);
            }
            _ => panic!("expected only a failed finish message"),
        }
    }

    /// Builds a unit whose job writes `libfoo.rlib`, after running `before_output`.
    fn build(
        unit: &TestUnit,
        storage: &Arc<SharedStorage>,
        before_output: impl FnOnce() + Send + 'static,
    ) -> Vec<Message> {
        let out_dir = unit.out_dir.clone();
        let body = Work::new(move |_| {
            before_output();
            SharedStorage::write_test_output(out_dir.join("libfoo.rlib"), "artifact");
            Ok(())
        });
        let outputs = TestUnitOutputs::Stored(Arc::clone(storage));
        run(unit.dirty_job(outputs, body).unwrap())
    }

    fn ready(job: Job) -> ReadyJob {
        job.resolve_command(|_| unreachable!())
            .unwrap()
            .admit(None)
            .unwrap()
    }

    /// Runs `job` to completion and returns the messages it sent, in order.
    fn run(job: Job) -> Vec<Message> {
        let messages = Arc::new(Queue::new(100));
        let state = JobState::new(
            JobId(0),
            Arc::clone(&messages),
            None,
            false,
            WarningHandling::Warn,
        );
        state.run_to_finish(ready(job));
        messages.try_pop_all()
    }

    #[test]
    fn metadata_then_panic_sends_one_terminal_error() {
        let dir = tempfile::tempdir().unwrap();
        let unit = TestUnit::new(dir.path());
        let id = JobId(1);
        let body = Work::new(|state| {
            // Fill the bounded diagnostic queue. Neither metadata nor
            // terminal failure may need capacity to release the owner.
            state.stderr("diagnostic".into())?;
            state.rmeta_produced();
            state.rmeta_produced();
            panic!("worker failure after metadata");
        });
        let job = unit.dirty_job(TestUnitOutputs::Diagnostics, body).unwrap();
        let messages = Arc::new(Queue::new(1));
        let state = JobState::new(id, messages.clone(), None, true, WarningHandling::Warn);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.run_to_finish(ready(job));
        }));
        assert!(result.is_err());
        assert!(matches!(
            &messages.try_pop_all()[..],
            [
                Message::Stderr(_),
                Message::Finish(JobId(1), Artifact::Metadata, Ok(None)),
                Message::Finish(JobId(1), Artifact::All, Err(_)),
            ]
        ));
    }

    #[test]
    fn shared_reference_tracks_successful_publications() {
        use crate::compiler::locking::UnitLocks;

        for order in [[0, 1], [1, 0]] {
            let dir = tempfile::tempdir().unwrap();
            let storage = Arc::new(SharedStorage::for_test(dir.path()));
            let mut units = [TestUnit::new(dir.path()), TestUnit::new(dir.path())];
            units[1].hash_path = dir.path().join("bin-foo");
            let mut locks = UnitLocks::default();
            locks.share_outputs(&[UnitIndex(0), UnitIndex(1)], None, None);
            let mut manifest = BTreeSet::new();
            let mut hashes = Vec::new();
            for (sequence, index) in order.into_iter().enumerate() {
                let unit = &units[index];
                let id = JobId(sequence as u32);
                let index = UnitIndex(index as u64);
                let Admission::Ready(None) = locks.admit(index, id, UnitAccess::Write).unwrap()
                else {
                    panic!("expected directory authority");
                };
                let reference = unit.output_hash_path.clone();
                let out = unit.out_dir.join("artifact");
                let body = Work::new(move |_| {
                    assert!(!reference.try_exists()?);
                    if out.try_exists()? {
                        fs::remove_file(&out)?;
                    }
                    SharedStorage::write_test_output(out, index.to_string());
                    Ok(())
                });
                let job = unit
                    .dirty_job(TestUnitOutputs::Stored(storage.clone()), body)
                    .unwrap();
                let messages = Arc::new(Queue::new(100));
                let state = JobState::new(id, messages.clone(), None, false, WarningHandling::Warn);
                state.run_to_finish(ready(job));
                let mut messages = messages.try_pop_all();
                let [Message::Finish(actual, Artifact::All, result)] = &mut messages[..] else {
                    panic!("expected a single terminal message");
                };
                assert_eq!(*actual, id);
                let hash = result.as_ref().unwrap().as_ref().unwrap().clone();
                assert_eq!(fs::read_to_string(&unit.output_hash_path).unwrap(), hash);
                assert!(manifest.is_empty());
                locks.settle(index, id, result, &mut manifest).unwrap();
                hashes.push(hash);
            }
            assert_ne!(hashes[0], hashes[1]);
            assert_eq!(manifest, BTreeSet::from([hashes[1].clone()]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_output_keeps_compiler_result_without_registration() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SharedStorage::for_test(dir.path()));
        let unit = TestUnit::new(dir.path());
        fs::write(&unit.output_hash_path, "0".repeat(64)).unwrap();
        let link = unit.out_dir.join("foreign");
        let messages = build(&unit, &storage, move || {
            std::os::unix::fs::symlink("missing", link).unwrap();
        });
        assert!(matches!(
            &messages[..],
            [Message::Finish(_, Artifact::All, Ok(None))]
        ));
        assert!(!unit.output_hash_path.exists());
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap().len(), 16);
        assert_eq!(
            fs::read(unit.out_dir.join("libfoo.rlib")).unwrap(),
            b"artifact"
        );
    }

    #[test]
    fn storage_registration_requires_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SharedStorage::for_test(dir.path()));

        // The fingerprint cannot be written, after the output was stored.
        let unit = TestUnit::new(&dir.path().join("fingerprint-obstructed"));
        let hash_path = unit.hash_path.clone();
        let messages = build(&unit, &storage, move || fs::create_dir(&hash_path).unwrap());
        assert_failed_without_storage_output(
            &messages,
            &format!("failed to write `{}`", unit.hash_path.display()),
        );
        let hash = fs::read_to_string(&unit.output_hash_path).unwrap();
        assert!(storage.unit_output_exists(&hash));
        assert!(unit.hash_path.is_dir());

        // The local reference cannot be written.
        let unit = TestUnit::new(&dir.path().join("hash-obstructed"));
        let output_hash_path = unit.output_hash_path.clone();
        let messages = build(&unit, &storage, move || {
            fs::create_dir(&output_hash_path).unwrap()
        });
        assert_failed_without_storage_output(
            &messages,
            &format!("failed to write `{}`", unit.output_hash_path.display()),
        );
        assert!(!unit.hash_path.exists());

        // A published unit reports its stored output.
        let unit = TestUnit::new(&dir.path().join("published"));
        fs::write(&unit.hash_path, "0123456789abcdef").unwrap();
        let messages = build(&unit, &storage, || {});
        let hash = fs::read_to_string(&unit.output_hash_path).unwrap();
        match &messages[..] {
            [Message::Finish(_, Artifact::All, Ok(Some(reported)))] => {
                assert_eq!(reported.to_string(), hash)
            }
            _ => panic!("expected a successful finish carrying the stored output"),
        }
        assert_eq!(fs::read_to_string(&unit.hash_path).unwrap().len(), 16);
    }
}
