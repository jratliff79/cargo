//! Executor requests and callbacks during concurrent builds.

use std::sync::{Arc, Mutex};

use cargo::CargoResult;
use cargo::compiler::{BuildRunner, CompileMode, DefaultExecutor, Executor, Unit, UserIntent};
use cargo::ops::{CompileOptions, compile_with_exec};
use cargo::workspace::{PackageId, Target, Workspace};
use cargo_util::{ExecStats, ProcessBuilder};

use super::*;

#[derive(Clone, Copy, Debug, Default)]
enum Rebuild {
    #[default]
    IfStale,
    Root,
    Executor,
}

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<&'static str>>,
    producer: Option<WrapperControls>,
    rebuild: Rebuild,
}

impl Executor for Recorder {
    fn exec(
        &self,
        cmd: &ProcessBuilder,
        id: PackageId,
        target: &Target,
        mode: CompileMode,
        stdout: &mut dyn FnMut(&str) -> CargoResult<()>,
        stderr: &mut dyn FnMut(&str) -> CargoResult<()>,
        capture_rusage: bool,
    ) -> (ExecStats, CargoResult<()>) {
        self.events.lock().unwrap().push(if target.is_lib() {
            "exec lib"
        } else {
            "exec bin"
        });
        DefaultExecutor.exec(cmd, id, target, mode, stdout, stderr, capture_rusage)
    }

    fn force_rebuild(&self, _unit: &Unit) -> bool {
        matches!(self.rebuild, Rebuild::Executor)
    }

    fn init(&self, _: &BuildRunner<'_, '_>, unit: &Unit) {
        self.events.lock().unwrap().push(if unit.target.is_lib() {
            "init lib"
        } else {
            "init bin"
        });
        if let Some(producer) = &self.producer {
            producer.resume("foo");
        }
    }
}

impl Recorder {
    fn compile(self, p: &Project, intent: UserIntent) -> Vec<&'static str> {
        // Match cargo-test-support's incremental setting. Set debug info
        // and metadata explicitly as their defaults depend on the channel.
        let gctx = crate::config::GlobalContextBuilder::new()
            .cwd(p.root())
            .env("CARGO_INCREMENTAL", "0")
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .unstable_flag("embed-metadata=yes")
            .unstable_flag("fine-grain-locking")
            .build();
        let ws = Workspace::new(&p.root().join("Cargo.toml"), &gctx).unwrap();
        let mut opts = CompileOptions::new(&gctx, intent).unwrap();
        opts.build_config.force_rebuild = matches!(self.rebuild, Rebuild::Root);
        let recorder = Arc::new(self);
        let exec: Arc<dyn Executor> = recorder.clone();
        compile_with_exec(&ws, &opts, &exec).unwrap();
        recorder.events.lock().unwrap().clone()
    }
}

#[cargo_test]
fn custom_executor_initializes_before_any_command_runs() {
    let p = project()
        .file(
            "Cargo.toml",
            &format!("{}\n[workspace]", basic_manifest("foo", "0.1.0")),
        )
        .file("src/lib.rs", "")
        .file("src/main.rs", "fn main() {}")
        .build();
    let events = Recorder::default().compile(&p, UserIntent::Build);
    assert_eq!(events, ["init lib", "init bin", "exec lib", "exec bin"]);
}

/// The peer publishes only after the follower has planned a dirty job.
/// A forced job must still run when the new result would otherwise match.
#[cargo_test]
fn forced_commands_ignore_a_compatible_peer() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    for rebuild in [Rebuild::IfStale, Rebuild::Root, Rebuild::Executor] {
        let p = project()
            .file(
                "Cargo.toml",
                &format!("{}\n[workspace]", basic_manifest("foo", "0.1.0")),
            )
            .file("src/lib.rs", "")
            .build();
        let controls = WrapperControls::new();
        let mut cmd = cargo(&p, &wrapper, &controls, "check -Zfine-grain-locking");
        cmd.env("WRAPPER_PAUSE", "foo")
            .env("CARGO_PROFILE_DEV_DEBUG", "0")
            .arg("-Zembed-metadata=yes");
        let mut peer = CargoProcess::spawn(cmd, &controls);
        peer.wait_entered("foo");
        let recorder = Recorder {
            producer: Some(controls),
            rebuild,
            ..Recorder::default()
        };
        let events = recorder.compile(&p, UserIntent::Check { test: false });
        peer.wait_success();
        // Repeat with a compatible, readable publication and no contention.
        let warm = Recorder {
            rebuild,
            ..Recorder::default()
        }
        .compile(&p, UserIntent::Check { test: false });
        match rebuild {
            Rebuild::IfStale => {
                assert_eq!(events, ["init lib"]);
                assert!(warm.is_empty());
            }
            Rebuild::Root | Rebuild::Executor => {
                assert_eq!(events, ["init lib", "exec lib"], "{rebuild:?}");
                assert_eq!(warm, events, "{rebuild:?}");
            }
        }
    }
}
