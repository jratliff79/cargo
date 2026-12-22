//! Observe what a child process asks the operating system for.
//!
//! This is evidence about cooperative programs and not a security boundary.
//! The kernel reports a request before it runs, so a program could change the
//! arguments in between. Reads that need no system call, such as environment
//! variables, never appear.

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[path = "linux.rs"]
mod imp;

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[path = "unsupported.rs"]
mod imp;

/// How long descendants may outlive the command before its observation is
/// considered incomplete.
const GRACE: Duration = Duration::from_secs(1);

/// A request made by an observed process. Paths are absolute, but can still
/// contain `..` and symbolic links.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    /// Open a file or a directory.
    Open(PathBuf),
    /// Query the existence, attributes or link target of a path.
    Inspect(PathBuf),
    /// Try to start a program. A search through `PATH` makes several attempts.
    Execute(PathBuf),
    /// Create a network or local socket.
    Socket,
}

/// Why the accesses of a command are not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// The command did not run, or ran without the recorder.
    NotRun,
    /// The operating system cannot observe processes, or refused to. Linux
    /// permits one observer for each process tree.
    Unsupported,
    /// A request could not be decoded.
    Undecodable,
    /// A descendant was still running after the command exited.
    Outlived,
}

/// The requests of a command and its descendants, in the order received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    Complete(Vec<Access>),
    Unavailable(Unavailable),
}

/// Records the accesses of a command run by
/// [`ProcessBuilder::exec_with_streaming`].
///
/// An observation covers a single run. Attach a new recorder to each command.
///
/// [`ProcessBuilder::exec_with_streaming`]: crate::ProcessBuilder::exec_with_streaming
#[derive(Clone, Debug, Default)]
pub struct AccessRecorder {
    delegates: Vec<PathBuf>,
    observation: Arc<Mutex<Option<Receiver<Observation>>>>,
}

impl AccessRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Omit `program` and everything it does or starts. Use this for a tool
    /// whose inputs the caller accounts for in another way.
    pub fn delegate(mut self, program: PathBuf) -> Self {
        self.delegates.push(program);
        self
    }

    /// Prepare to observe the next process that `command` spawns.
    pub(crate) fn attach(&self, command: &mut Command) {
        *self.observation.lock().unwrap() = imp::attach(command, &self.delegates);
    }

    /// Return the observation once the command has exited.
    pub fn finish(&self) -> Observation {
        let Some(observation) = self.observation.lock().unwrap().take() else {
            return Observation::Unavailable(Unavailable::NotRun);
        };
        observation.recv_timeout(GRACE).unwrap_or_else(|error| {
            Observation::Unavailable(match error {
                RecvTimeoutError::Timeout => Unavailable::Outlived,
                RecvTimeoutError::Disconnected => Unavailable::Unsupported,
            })
        })
    }
}
