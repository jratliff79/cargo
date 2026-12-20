//! See [`JobState`].

use std::cell::Cell;
use std::marker;
use std::mem::DropGuard;
use std::sync::Arc;

use cargo_util::{ExecStats, ProcessBuilder};

use super::{Artifact, DiagDedupe, JobId, Message, ReadyJob};
use crate::CargoResult;
use crate::compiler::future_incompat::FutureBreakageItem;
use crate::compiler::timings::SectionTiming;
use crate::context::WarningHandling;
use crate::util::Queue;
use crate::util::interning::InternedString;

/// Pipelined consumers require a notification even when the compiler is
/// skipped. An actual metadata event also contributes to build timings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MetadataState {
    Optional,
    Required,
    Reported,
}

/// A `JobState` is constructed by `JobQueue::run` and passed to `ReadyJob::run`. It includes everything
/// necessary to communicate between the main thread and the execution of the job.
///
/// The job may execute on either a dedicated thread or the main thread. If the job executes on the
/// main thread, the `output` field must be set to prevent a deadlock.
pub struct JobState<'a, 'gctx> {
    /// Channel back to the main thread to coordinate messages and such.
    ///
    /// When the `output` field is `Some`, care must be taken to avoid calling `push_bounded` on
    /// the message queue to prevent a deadlock.
    messages: Arc<Queue<Message>>,

    /// Normally output is sent to the job queue with backpressure. When the job is fresh
    /// however we need to immediately display the output to prevent a deadlock as the
    /// output messages are processed on the same thread as they are sent from. `output`
    /// defines where to output in this case.
    ///
    /// Currently the [`Shell`] inside [`GlobalContext`] is wrapped in a `RefCell` and thus can't
    /// be passed between threads. This means that it isn't possible for multiple output messages
    /// to be interleaved. In the future, it may be wrapped in a `Mutex` instead. In this case
    /// interleaving is still prevented as the lock would be held for the whole printing of an
    /// output message.
    ///
    /// [`Shell`]: cargo_util_terminal::Shell
    /// [`GlobalContext`]: crate::GlobalContext
    output: Option<&'a DiagDedupe<'gctx>>,

    /// The job id that this state is associated with, used when sending
    /// messages back to the main thread.
    id: JobId,

    pub(in crate::compiler) measurement:
        Option<Box<crate::shared_storage::build_cache::report::Measurement>>,
    metadata: Cell<MetadataState>,
    /// A compiled library is discoverable only after the local write succeeds.
    pub(in crate::compiler) cache_publication:
        Cell<Option<Box<crate::shared_storage::build_cache::Publication>>>,

    warning_handling: WarningHandling,

    // Historical versions of Cargo made use of the `'a` argument here, so to
    // leave the door open to future refactorings keep it here.
    _marker: marker::PhantomData<&'a ()>,
}

impl<'a, 'gctx> JobState<'a, 'gctx> {
    pub(super) fn new(
        id: JobId,
        messages: Arc<Queue<Message>>,
        output: Option<&'a DiagDedupe<'gctx>>,
        rmeta_required: bool,
        warning_handling: WarningHandling,
    ) -> Self {
        Self {
            messages,
            output,
            id,
            cache_publication: Cell::new(None),
            measurement: None,
            metadata: Cell::new(if rmeta_required {
                MetadataState::Required
            } else {
                MetadataState::Optional
            }),
            warning_handling,
            _marker: marker::PhantomData,
        }
    }

    pub fn running(&self, cmd: &ProcessBuilder) {
        self.messages.push(Message::Run(self.id, cmd.to_string()));
    }

    pub fn stdout(&self, stdout: String) -> CargoResult<()> {
        if let Some(dedupe) = self.output {
            writeln!(dedupe.gctx.shell().out(), "{}", stdout)?;
        } else {
            self.messages.push_bounded(Message::Stdout(stdout));
        }
        Ok(())
    }

    pub fn stderr(&self, stderr: String) -> CargoResult<()> {
        if let Some(dedupe) = self.output {
            let mut shell = dedupe.gctx.shell();
            shell.print_ansi_stderr(stderr.as_bytes())?;
            shell.err().write_all(b"\n")?;
        } else {
            self.messages.push_bounded(Message::Stderr(stderr));
        }
        Ok(())
    }

    /// See [`Message::Diagnostic`] and [`Message::WarningCount`].
    pub fn emit_diag(
        &self,
        level: &str,
        diag: String,
        lint: bool,
        fixable: bool,
    ) -> CargoResult<()> {
        if level == "warning" && lint && self.warning_handling == WarningHandling::Allow {
            tracing::warn!("{diag}");
        } else if let Some(dedupe) = self.output {
            let emitted = dedupe.emit_diag(&diag)?;
            if level == "warning" {
                self.messages.push(Message::WarningCount {
                    id: self.id,
                    lint,
                    emitted,
                    fixable,
                });
            }
        } else {
            self.messages.push_bounded(Message::Diagnostic {
                id: self.id,
                level: level.to_string(),
                diag,
                lint,
                fixable,
            });
        }
        Ok(())
    }

    /// See [`Message::Warning`].
    pub fn warning(&self, warning: String) {
        self.messages.push_bounded(Message::Warning {
            id: self.id,
            warning,
        });
    }

    /// Notify the coordinator when the first metadata artifact is ready.
    pub fn rmeta_produced(&self) {
        if self.metadata.replace(MetadataState::Reported) == MetadataState::Reported {
            return;
        }
        if let Some(report) = &self.measurement {
            report.metadata_ready();
        }
        self.messages
            .push(Message::Finish(self.id, Artifact::Metadata, Ok(None)));
    }

    pub fn on_section_timing_emitted(&self, section: SectionTiming) {
        self.messages.push(Message::SectionTiming(self.id, section));
    }

    /// Retain process statistics for the job report and forward peak memory
    /// to the timings collector.
    pub fn record_stats(&self, stats: ExecStats) {
        if let Some(measurement) = &self.measurement {
            measurement.stats.set(stats);
        }
        if let Some(bytes) = stats.peak_rss {
            self.messages.push(Message::PeakMemory(self.id, bytes));
        }
    }

    /// Drives a [`ReadyJob`] to finish. This ensures that a [`Message::Finish`] is
    /// sent even if our job panics.
    pub(super) fn run_to_finish(self, job: ReadyJob) {
        // Use a DropGuard to guarantee that
        // a `Finish` message is sent even if our job panics.
        // We shouldn't panic unless there's a bug in Cargo,
        // so we just need to make sure nothing hangs by accident.
        let on_panic = DropGuard::new((), |()| {
            let err = Err(anyhow::format_err!("worker panicked"));
            self.messages
                .push(Message::Finish(self.id, Artifact::All, err));
        });
        if matches!(job, ReadyJob::Reuse { .. })
            && let Some(report) = &self.measurement
        {
            report.decide(crate::shared_storage::build_cache::report::Decision::Fresh);
        }
        let result = job.run(&self);
        if let Some(report) = &self.measurement {
            report.finish(result.is_ok());
        }

        // Fresh jobs do not run rustc but must still unblock their consumers.
        if self.metadata.get() == MetadataState::Required && result.is_ok() {
            self.rmeta_produced();
        }

        DropGuard::dismiss(on_panic);
        self.messages
            .push(Message::Finish(self.id, Artifact::All, result));
    }

    pub fn future_incompat_report(&self, report: Vec<FutureBreakageItem>) {
        self.messages
            .push(Message::FutureIncompatReport(self.id, report));
    }

    /// The rustc emitted the list of unused `--extern` args.
    ///
    /// This is useful for checking unused dependencies.
    /// Should only be called once, as the compiler only emits it once per compilation.
    pub fn unused_externs(&self, unused_externs: std::collections::BTreeSet<InternedString>) {
        self.messages
            .push(Message::UnusedExterns(self.id, unused_externs));
    }
}
