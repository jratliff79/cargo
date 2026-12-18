//! Unit lock ownership before dispatch, during execution, and on failure.

use super::*;

/// These examples have distinct unit locks but the same final filename.
/// Wait for the queue to park the second job before releasing the first.
#[cargo_test]
fn colliding_examples_wait_for_the_first_writer() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file(
                "Cargo.toml",
                "[workspace]\nmembers=['a', 'b']\nresolver='2'",
            )
            .file("a/Cargo.toml", &basic_manifest("a", "1.0.0"))
            .file("a/examples/shared.rs", "fn main() {}")
            .file("b/Cargo.toml", &basic_manifest("b", "1.0.0"))
            .file("b/examples/shared.rs", "fn main() {}")
            .build();
        let controls = WrapperControls::new();
        let mut cmd = cargo(&p, &wrapper, &controls, "build --workspace --examples -j2");
        cmd.args(locking.args())
            .env("CARGO_LOG", "cargo::compiler::job_queue=trace")
            .env("WRAPPER_PAUSE", "shared");
        let mut build = CargoProcess::spawn(cmd, &controls);
        build.wait_entered("shared");
        build.wait_for_stderr("waiting for a job with overlapping outputs");
        assert_eq!(controls.invocations(), ["shared"]);
        controls.resume("shared");
        build.wait_success();
        assert_eq!(controls.invocations(), ["shared", "shared"]);
    }
}

/// An empty regular file opens like a named jobserver pipe, but reads
/// always return EOF. A failing request must not recreate its own demand.
#[cfg(unix)]
#[cargo_test]
fn failed_token_request_does_not_spin_with_keep_going() {
    let p = project()
        .file("Cargo.toml", "[workspace]\nmembers=['a','b']\nresolver='2'")
        .file("a/Cargo.toml", &basic_manifest("a", "1.0.0"))
        .file("a/src/lib.rs", "")
        .file("b/Cargo.toml", &basic_manifest("b", "1.0.0"))
        .file("b/src/lib.rs", "")
        .file("empty", "")
        .build();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &recording_wrapper(),
        &controls,
        "check --workspace --keep-going",
    );
    cmd.env("CARGO_MAKEFLAGS", "--jobserver-auth=fifo:empty")
        .env("WRAPPER_PAUSE", "a,b")
        .env("CARGO_LOG", "cargo::compiler::job_queue=trace");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_for_stderr("failed to acquire jobserver token");
    build.wait_until("first worker", || {
        controls.entered("a") || controls.entered("b")
    });
    controls.resume("a");
    controls.resume("b");
    let CargoExit { status, stderr } = build.wait();
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert_eq!(
        stderr.matches("requesting jobserver token").count(),
        1,
        "{stderr}"
    );
    let mut commands = controls.invocations();
    commands.sort();
    assert_eq!(commands, ["a", "b"]);
}

/// A fresh job can replay its diagnostics on the scheduler while the only
/// worker is still compiling an independent, higher-priority dependency.
#[cargo_test]
fn replay_does_not_wait_for_a_worker() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file(
                "Cargo.toml",
                "[workspace]\nmembers=['parent','slow','warm']\nresolver='2'",
            )
            .file(
                "parent/Cargo.toml",
                &format!(
                    "{}\n[dependencies]\nslow={{path='../slow'}}",
                    basic_manifest("parent", "1.0.0")
                ),
            )
            .file("parent/src/lib.rs", "")
            .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
            .file(
                "slow/src/lib.rs",
                r#"pub const INPUT: &str = env!("VARIANT");"#,
            )
            .file("warm/Cargo.toml", &basic_manifest("warm", "1.0.0"))
            .file("warm/src/lib.rs", "")
            .build();
        let check = |controls: &WrapperControls| {
            let mut cmd = cargo(&p, &wrapper, controls, "check -v --workspace -j1");
            cmd.args(locking.args());
            cmd
        };
        check(&WrapperControls::new()).env("VARIANT", "old").run();
        let controls = WrapperControls::new();
        let mut cmd = check(&controls);
        cmd.env("VARIANT", "new").env("WRAPPER_PAUSE", "slow");
        let mut build = CargoProcess::spawn(cmd, &controls);
        build.wait_entered("slow");
        build.wait_for_stderr("Fresh warm");
        assert_eq!(controls.invocations(), ["slow"]);
        controls.resume("slow");
        build.wait_success();
        assert_eq!(controls.invocations(), ["slow", "parent"]);
    }
}

/// Both dependencies outrank the fresh root. Once the first worker
/// starts, ask for a second slot before replaying the cached root.
#[cargo_test]
fn replay_does_not_delay_a_worker_request() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file(
                "Cargo.toml",
                "[workspace]\nmembers=['parent','a','b','warm']\nresolver='2'",
            )
            .file(
                "parent/Cargo.toml",
                &format!(
                    "{}\n[dependencies]\na={{path='../a'}}\nb={{path='../b'}}",
                    basic_manifest("parent", "1.0.0")
                ),
            )
            .file("parent/src/lib.rs", "")
            .file("a/Cargo.toml", &basic_manifest("a", "1.0.0"))
            .file(
                "a/src/lib.rs",
                r#"pub const INPUT: &str = env!("VARIANT");"#,
            )
            .file("b/Cargo.toml", &basic_manifest("b", "1.0.0"))
            .file(
                "b/src/lib.rs",
                r#"pub const INPUT: &str = env!("VARIANT");"#,
            )
            .file("warm/Cargo.toml", &basic_manifest("warm", "1.0.0"))
            .file("warm/src/lib.rs", "")
            .build();
        let check = |controls: &WrapperControls| {
            let mut cmd = cargo(&p, &wrapper, controls, "check -v --workspace -j2");
            cmd.args(locking.args());
            cmd
        };
        check(&WrapperControls::new()).env("VARIANT", "old").run();
        let controls = WrapperControls::new();
        let mut cmd = check(&controls);
        cmd.env("VARIANT", "new")
            .env("WRAPPER_PAUSE", "a,b")
            .env("CARGO_LOG", "cargo::compiler::job_queue=trace");
        let mut build = CargoProcess::spawn(cmd, &controls);
        build.wait_entered("a");
        build.wait_entered("b");
        build.wait_for_stderr("Fresh warm");
        let stderr = build.stderr();
        let (before, _) = stderr.split_once("Fresh warm").unwrap();
        assert!(before.contains("requesting jobserver token"), "{stderr}");
        controls.resume("a");
        controls.resume("b");
        build.wait_success();
    }
}
