//! Unit lock ownership before dispatch, during execution, and on failure.
//!
//! Tests simulating unsupported locks require the debug-only file locking hook.

use super::*;

#[cargo_test]
fn blocked_writer_does_not_consume_the_only_slot() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers = ['blocked', 'consumer', 'free']\nresolver='2'",
        )
        .file("blocked/Cargo.toml", &basic_manifest("blocked", "1.0.0"))
        .file("blocked/src/lib.rs", WARNING_LIB)
        // A dependent gives `blocked` higher priority than `free`.
        .file(
            "consumer/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nblocked = {{ path = '../blocked' }}",
                basic_manifest("consumer", "1.0.0")
            ),
        )
        .file(
            "consumer/src/lib.rs",
            "pub fn value() -> &'static str { blocked::f() }",
        )
        .file("free/Cargo.toml", &basic_manifest("free", "1.0.0"))
        .file("free/src/lib.rs", WARNING_LIB)
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check --workspace -v -j1 -Zfine-grain-locking",
        );
        cmd.env("VARIANT", variant);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let blocked = UnitFiles::find(&p.build_dir(), "blocked");
    let before = blocked.snapshot();
    let reader = ReadPeer::lock(&p.build_dir(), &blocked);
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "free");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("free");
    let stderr = build.stderr();
    let blocked_at = stderr.find("waiting for unit lock").unwrap();
    assert!(
        blocked_at < stderr.find("Checking free").unwrap(),
        "{stderr}"
    );
    assert_eq!(blocked.snapshot(), before);
    assert_eq!(controls.invocations(), ["free"]);
    drop(reader);
    controls.resume("free");
    build.wait_success();
    assert_eq!(controls.invocations(), ["free", "blocked", "consumer"]);
}

/// The wrapper forwards real rustc output, including the metadata event.
/// A subsequent failure cannot surrender the files to a competing writer.
#[cargo_test]
fn failed_unit_after_rmeta_lock_while_peer_runs() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["mid", "consumer", "slow"]
            resolver = "2"
        "#,
        )
        .file("mid/Cargo.toml", &basic_manifest("mid", "1.0.0"))
        .file("mid/src/lib.rs", "pub fn value() {}")
        .file(
            "consumer/Cargo.toml",
            r#"
            [package]
            name = "consumer"
            version = "1.0.0"
            edition = "2021"
            [dependencies]
            mid = { path = "../mid" }
        "#,
        )
        .file("consumer/src/lib.rs", "pub fn call() { mid::value() }")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "build --workspace --keep-going -j3 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "slow")
        .env("WRAPPER_FAIL_AFTER", "mid");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_for_stderr("could not compile `mid`");
    let lock = p
        .glob("target/debug/build/mid/*/.lock")
        .next()
        .unwrap()
        .unwrap();
    assert!(Probe::Shared.try_lock(&lock).is_none());
    assert!(Probe::Exclusive.try_lock(&lock).is_none());
    build.assert_running();
    controls.resume("slow");
    let result = build.wait();
    assert!(!result.status.success());
    let _writer = Probe::Exclusive.try_lock(&lock).unwrap();
}

/// Before any metadata has been exposed, a failed unit must not retain
/// its writer until every unrelated job in the invocation completes.
#[cargo_test]
fn failed_writer_releases_unexposed_outputs() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers = ['broken', 'slow']\nresolver='2'",
        )
        .file("broken/Cargo.toml", &basic_manifest("broken", "1.0.0"))
        .file("broken/src/lib.rs", "")
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", "")
        .build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "check --workspace --keep-going -j2 -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "slow")
        .env("WRAPPER_FAIL", "broken");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_for_stderr("could not compile `broken`");
    let lock = p
        .glob("target/debug/build/broken/*/.lock")
        .next()
        .unwrap()
        .unwrap();
    let _writer = Probe::Exclusive.try_lock(&lock).unwrap();
    build.assert_running();
    controls.resume("slow");
    assert!(!build.wait().status.success());
}

#[cargo_test]
fn fresh_replay_keeps_progress_hidden() {
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file(
                ".cargo/config.toml",
                "[term]\nprogress = { when = 'always', width = 100 }",
            )
            .file("src/lib.rs", "")
            .build();
        let check = || {
            let mut cmd = p.cargo("check");
            cmd.args(locking.args())
                .masquerade_as_nightly_cargo(&["fine-grain-locking"]);
            cmd
        };
        check().with_stderr_contains("[BUILDING] [..]").run();
        check()
            .with_stderr_does_not_contain("[BUILDING] [..]")
            .run();
    }
}

#[cargo_test]
fn keep_going_after_first_dispatch_error() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["broken", "consumer", "one", "two", "also"]
            resolver = "2"
        "#,
        )
        .file(
            "consumer/Cargo.toml",
            r#"
            [package]
            name = "consumer"
            version = "1.0.0"
            edition = "2021"
            [dependencies]
            broken = { path = "../broken" }
        "#,
        )
        .file("consumer/src/lib.rs", "")
        .file("broken/Cargo.toml", &basic_manifest("broken", "1.0.0"))
        .file("broken/src/lib.rs", WARNING_LIB)
        .file("also/Cargo.toml", &basic_manifest("also", "1.0.0"))
        .file("also/src/lib.rs", WARNING_LIB)
        .file("one/Cargo.toml", &basic_manifest("one", "1.0.0"))
        .file("one/src/lib.rs", WARNING_LIB)
        .file("two/Cargo.toml", &basic_manifest("two", "1.0.0"))
        .file("two/src/lib.rs", WARNING_LIB)
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check -j1 --workspace --keep-going -Zfine-grain-locking",
        );
        cmd.env("VARIANT", variant);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    // The dependency with a waiting consumer has priority over the leaves.
    // Report both admission errors and still run both unaffected commands.
    for name in ["broken", "also"] {
        let unit = UnitFiles::find(&p.build_dir(), name);
        fs::remove_file(unit.fingerprint_hash()).unwrap();
        fs::create_dir(unit.fingerprint_hash()).unwrap();
    }
    let controls = WrapperControls::new();
    let result = CargoProcess::spawn(check(&controls, "new"), &controls).wait();
    assert!(!result.status.success());
    assert_eq!(
        result.stderr.matches("failed to write").count(),
        2,
        "{}",
        result.stderr
    );
    let mut commands = controls.invocations();
    commands.sort();
    assert_eq!(commands, ["one", "two"]);
}

#[cfg(debug_assertions)]
#[cargo_test]
fn failed_admission_prevents_fresh_package_status() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "1.0.0"))
        .file("src/bin/a.rs", r#"fn main() { let _ = env!("A_INPUT"); }"#)
        .file("src/bin/b.rs", r#"fn main() { let _ = env!("B_INPUT"); }"#)
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check --bins -v --keep-going -Zfine-grain-locking",
        );
        cmd.env("A_INPUT", "old").env("B_INPUT", "old");
        cmd
    };
    check(&WrapperControls::new()).run();
    // Exercise each sibling as the only writer, regardless of queue order.
    for name in ["A_INPUT", "B_INPUT"] {
        let controls = WrapperControls::new();
        let mut cmd = check(&controls);
        cmd.env(name, "new")
            .env("__CARGO_TEST_FILE_LOCKING_UNSUPPORTED", ".lock:write");
        let CargoExit { status, stderr } = CargoProcess::spawn(cmd, &controls).wait();
        assert_eq!(status.code(), Some(101), "{stderr}");
        assert!(stderr.contains("locking became unsupported"), "{stderr}");
        assert!(!stderr.contains("Fresh app "), "{stderr}");
        assert!(controls.invocations().is_empty());
    }
}

#[cfg(debug_assertions)]
#[cargo_test]
fn lost_lock_support_prevents_writes() {
    if !locking_supported() {
        return;
    }
    let p = warning_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(&p, &wrapper, controls, "check -Zfine-grain-locking");
        cmd.env("VARIANT", variant);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    let before = foo.snapshot();
    let controls = WrapperControls::new();
    check(&controls, "new")
        .env("__CARGO_TEST_FILE_LOCKING_UNSUPPORTED", ".lock:write")
        .with_status(101)
        .with_stderr_contains("[ERROR] locking became unsupported for `[..]`")
        .run();
    assert_eq!(foo.snapshot(), before);
    assert!(controls.invocations().is_empty());
}

#[cfg(debug_assertions)]
#[cargo_test]
fn unsupported_writer_still_invalidates() {
    let p = registry_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check -Zfine-grain-locking -Zshared-object-storage",
        );
        cmd.env("VARIANT", variant)
            .env("__CARGO_TEST_FILE_LOCKING_UNSUPPORTED", ".lock");
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let bar = UnitFiles::find(&p.build_dir(), "bar");
    bar.assert_published();
    let previous = reference_to_existing_object(&bar);
    fs::write(bar.message_cache(), "stale message").unwrap();
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "bar");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("bar");
    bar.assert_invalid();
    assert!(!exists(&bar.message_cache()));
    assert!(!exists(&bar.output_hash()));
    controls.abort("bar");
    assert!(!build.wait().status.success());
    bar.assert_invalid();
    let controls = WrapperControls::new();
    check(&controls, "new").run();
    assert!(controls.compiled("bar"));
    assert_ne!(reference_to_existing_object(&bar), previous);
}

/// The slow compiler occupies the implicit slot. Once the peer lets go,
/// Cargo needs a second slot even if the slow command sends no messages.
#[cargo_test]
fn released_writer_can_start_while_another_worker_is_paused() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers = ['blocked', 'slow']\nresolver='2'",
        )
        .file("blocked/Cargo.toml", &basic_manifest("blocked", "1.0.0"))
        .file("blocked/src/lib.rs", WARNING_LIB)
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file("slow/src/lib.rs", WARNING_LIB)
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check --workspace -j2 -Zfine-grain-locking",
        );
        cmd.env("VARIANT", variant);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let blocked = UnitFiles::find(&p.build_dir(), "blocked");
    let peer = ReadPeer::lock(&p.build_dir(), &blocked);
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "slow");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_for_stderr("waiting for unit lock");
    assert_eq!(controls.invocations(), ["slow"]);
    drop(peer);
    build.wait_until("released command", || controls.compiled("blocked"));
    controls.resume("slow");
    build.wait_success();
    assert_eq!(controls.invocations(), ["slow", "blocked"]);
}

fn colliding_examples() -> Project {
    project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['a', 'b']\nresolver='2'",
        )
        .file("a/Cargo.toml", &basic_manifest("a", "1.0.0"))
        .file("a/examples/shared.rs", "fn main() {}")
        .file("b/Cargo.toml", &basic_manifest("b", "1.0.0"))
        .file("b/examples/shared.rs", "fn main() {}")
        .build()
}

#[cargo_test]
fn colliding_examples_are_reported_once_across_attempts() {
    if !locking_supported() {
        return;
    }
    let p = colliding_examples();
    let wrapper = recording_wrapper();
    let build = |controls: &WrapperControls| {
        cargo(
            &p,
            &wrapper,
            controls,
            "build --workspace --examples -v -Zfine-grain-locking",
        )
    };
    let controls = WrapperControls::new();
    let first = CargoProcess::spawn(build(&controls), &controls).wait();
    assert!(first.status.success(), "{}", first.stderr);
    let warnings = |stderr: &str| stderr.matches("output filename collision at").count();
    assert!(warnings(&first.stderr) > 0, "{}", first.stderr);

    p.root().move_into_the_past();
    p.build_dir().move_into_the_past();
    p.change_file(
        "a/examples/shared.rs",
        "fn main() { println!(\"changed\"); }",
    );
    let lock = p
        .glob("target/debug/build/a/*/.lock")
        .next()
        .unwrap()
        .unwrap();
    let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let reader = UnitReader::lock(&lock);
    let controls = WrapperControls::new();
    let mut child = CargoProcess::spawn(build(&controls), &controls);
    child.wait_for_stderr("waiting for file lock on build directory");
    drop(reader);
    drop(directory);
    let exit = child.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert_eq!(
        warnings(&exit.stderr),
        warnings(&first.stderr),
        "{}",
        exit.stderr
    );
}

/// These examples have distinct unit locks but the same final filename.
/// Wait for the queue to park the second job before releasing the first.
#[cargo_test]
fn colliding_examples_wait_for_the_first_writer() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = colliding_examples();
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
