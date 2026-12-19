//! Progress and recovery when another build owns a conflicting key.

use super::*;

#[cargo_test]
fn analysis_includes_units_blocked_by_a_failed_dependency() {
    let p = parent_and_dependency_project(DependencyKind::Path);
    p.change_file("d/src/lib.rs", r#"compile_error!("dependency failed");"#);
    p.cargo("check -Zfine-grain-locking -Zbuild-analysis --timings")
        .env("CARGO_BUILD_ANALYSIS_ENABLED", "true")
        .masquerade_as_nightly_cargo(&["fine-grain-locking", "build-analysis"])
        .with_status(101)
        .with_stderr_contains("[ERROR] dependency failed")
        .run();
    assert_fingerprint_log(serde_json::json!({"d":"new", "p":"new"}));
}

/// The first attempt can inspect both keys. Each process then wants to
/// write the unit that the other process intends to keep reading.
#[cargo_test]
fn conflicting_readers_make_progress() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["left", "right", "parent"]
            resolver = "2"
        "#,
        )
        // Neither reader is finished until their common consumer runs.
        .file(
            "parent/Cargo.toml",
            r#"
            [package]
            name = "parent"
            version = "1.0.0"
            edition = "2021"
            [dependencies]
            left = { path = "../left" }
            right = { path = "../right" }
        "#,
        )
        .file("parent/src/lib.rs", "")
        .file("left/Cargo.toml", &basic_manifest("left", "1.0.0"))
        .file("left/src/lib.rs", r#"pub const X: &str = env!("LEFT");"#)
        .file("right/Cargo.toml", &basic_manifest("right", "1.0.0"))
        .file("right/src/lib.rs", r#"pub const X: &str = env!("RIGHT");"#)
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, left: &str, right: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check --workspace -j1 -v -Zfine-grain-locking",
        );
        cmd.env("LEFT", left).env("RIGHT", right);
        cmd
    };
    check(&WrapperControls::new(), "old", "old").run();
    let left = UnitFiles::find(&p.build_dir(), "left");
    let right = UnitFiles::find(&p.build_dir(), "right");
    let left_peer = ReadPeer::lock(&p.build_dir(), &left);
    let right_peer = ReadPeer::lock(&p.build_dir(), &right);
    let a = WrapperControls::new();
    let b = WrapperControls::new();
    let mut first = CargoProcess::spawn(check(&a, "new", "old"), &a);
    let mut second = CargoProcess::spawn(check(&b, "old", "new"), &b);
    first.wait_for_stderr("waiting for unit lock");
    second.wait_for_stderr("waiting for unit lock");
    assert!(a.invocations().is_empty() && b.invocations().is_empty());
    drop(left_peer);
    drop(right_peer);

    let mut retries = 0;
    for result in [first.wait(), second.wait()] {
        assert!(result.status.success(), "{}", result.stderr);
        let count = result
            .stderr
            .matches("build with exclusive directory access")
            .count();
        assert!(count <= 1, "{}", result.stderr);
        retries += count;
    }
    assert!(retries > 0);
    assert!(a.compiled("left"));
    assert!(b.compiled("right"));
}

/// Once the writer defers, make its next probe hit EMFILE. Keeping only
/// stdin, stdout and stderr available also prevents the exclusive retry
/// from opening its files. This must be a hard error after a single retry.
#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
#[cargo_test]
fn descriptor_pressure_after_inspection() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", r#"pub const S: &str = env!("VALUE");"#)
        .build();
    let check = |value: &str| {
        let mut cmd = p.cargo("check -v -Zfine-grain-locking");
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"])
            .env("VALUE", value);
        cmd
    };
    check("old").run();
    let unit = UnitFiles::find(&p.build_dir(), "foo");
    let before = unit.snapshot();
    // A reader would let the conflict deadline race the limit change.
    // Waiting on a lone writer cannot form a cycle.
    let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let writer = Probe::Exclusive.try_lock(&unit.lock()).unwrap();
    let mut child = CargoProcess::spawn(check("new"), &WrapperControls::new());
    child.wait_for_stderr("waiting for unit lock");

    set_descriptor_limit(&child, 3);
    // A regression that opens the directory on retry must fail an
    // assertion instead of waiting on the test's reader.
    drop(directory);
    let result = child.wait();
    assert_eq!(result.status.code(), Some(101), "{}", result.stderr);
    assert_eq!(
        result
            .stderr
            .matches("insufficient file descriptors for unit locks")
            .count(),
        1,
        "{}",
        result.stderr
    );
    assert!(
        result
            .stderr
            .contains(&format!("os error {}", libc::EMFILE)),
        "{}",
        result.stderr
    );
    assert!(
        !result.stderr.contains("contention on unit lock"),
        "{}",
        result.stderr
    );
    assert_eq!(unit.snapshot(), before);
    drop(writer);
    check("new").run();
    unit.assert_published();
}

/// All jobs start dirty, each with its own vacant guard slot. Executable
/// roots retain their guards through finalization, so the worker budget
/// shrinks even when earlier commands finish.
#[cfg(target_os = "linux")]
#[cargo_test]
fn descriptor_budget_bounds_running_commands() {
    if !locking_supported() {
        return;
    }
    let names = (0..24).map(|i| format!("pkg{i}")).collect::<Vec<_>>();
    let mut builder = project().file(
        "Cargo.toml",
        "[workspace]\nmembers=['units/*']\nresolver='2'",
    );
    for name in &names {
        builder = builder
            .file(
                &format!("units/{name}/Cargo.toml"),
                &basic_manifest(name, "1.0.0"),
            )
            .file(&format!("units/{name}/src/main.rs"), "fn main() {}");
    }
    let p = builder.build();
    let controls = WrapperControls::new();
    let mut cmd = limited_cargo(&p, 96);
    cmd.args(&["check", "--workspace", "-v", "-j16", "-Zfine-grain-locking"])
        .env("RUSTC_WRAPPER", recording_wrapper())
        .env("WRAPPER_DIR", &controls.dir)
        .env("WRAPPER_PAUSE", names.join(","))
        .env(
            "CARGO_LOG",
            "cargo::compiler::locking=debug,cargo::compiler::job_queue=trace",
        )
        .masquerade_as_nightly_cargo(&["fine-grain-locking"]);
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_for_stderr("unit lock descriptor budget");
    let log = build.stderr();
    assert!(!log.contains("Retrying"), "{log}");
    let budget = log
        .lines()
        .find(|line| line.contains("unit lock descriptor budget"))
        .unwrap();
    assert_eq!(budget_field(budget, "keys="), names.len());
    let limit = budget_field(budget, "limit=");
    assert_eq!(limit, 96, "{budget}");
    let slots = limit - budget_field(budget, "occupied=") - 32;
    // Initially each worker also needs one guard. Lending allows more
    // jobs to start than the steady limit once every guard is held.
    // Include the guard in both the running and simultaneous spawn bounds.
    let peak = (slots / 5).min((slots + 16) / 9);
    let floor = budget_field(budget, "base_workers=");
    assert!(floor > 0 && peak > floor && peak < 16, "{budget}");
    build.wait_for_stderr("due to the file descriptor limit");
    build.wait_until("full initial worker capacity", || {
        controls.pending().unwrap().len() >= peak
    });
    for name in &names {
        controls.resume(name);
    }
    let exit = build.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    let mut active = 0;
    let mut started = 0;
    for line in exit.stderr.lines() {
        if line.contains("cargo::compiler::job_queue: start ") {
            started += 1;
            active += 1;
            assert!(
                active * 4 + started <= slots && active * 8 + started <= slots + 16,
                "{line}, {active} workers after {started} starts, {budget}"
            );
        } else if line.contains("cargo::compiler::job_queue: end: JobId(") {
            active -= 1;
        }
    }
    assert_eq!(started, names.len());
    assert_eq!(active, 0);
}

/// Two workers and their guards fit exactly, even though the budget
/// for the next command falls below the number of running workers.
#[cfg(target_os = "linux")]
#[cargo_test]
fn descriptor_budget_does_not_report_running_jobs_as_limited() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            &(basic_manifest("foo", "1.0.0") + "\n[dependencies]\na={path='a'}\nb={path='b'}\n"),
        )
        .file("src/lib.rs", "")
        .file("a/Cargo.toml", &basic_manifest("a", "1.0.0"))
        .file("a/src/lib.rs", WARNING_LIB)
        .file("b/Cargo.toml", &basic_manifest("b", "1.0.0"))
        .file("b/src/lib.rs", WARNING_LIB)
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, limit: usize, variant: &str| {
        let mut cmd = limited_cargo(&p, limit);
        cmd.args(&["check", "-v", "-j4", "-Zfine-grain-locking"])
            .env("RUSTC_WRAPPER", &wrapper)
            .env("WRAPPER_DIR", &controls.dir)
            .env("VARIANT", variant)
            .env("CARGO_LOG", "cargo::compiler::locking=debug")
            .masquerade_as_nightly_cargo(&["fine-grain-locking"]);
        cmd
    };
    let controls = WrapperControls::new();
    let warm = CargoProcess::spawn(check(&controls, 96, "old"), &controls).wait();
    assert!(warm.status.success(), "{}", warm.stderr);
    let budget = warm
        .stderr
        .lines()
        .find(|line| line.contains("unit lock descriptor budget"))
        .unwrap();
    let limit = budget_field(budget, "occupied=") + 32 + 2 * 5;

    let controls = WrapperControls::new();
    let mut cmd = check(&controls, limit, "new");
    cmd.env("WRAPPER_PAUSE", "a,b");
    let mut build = CargoProcess::spawn(cmd, &controls);
    for name in ["a", "b"] {
        build.wait_entered(name);
    }
    for name in ["a", "b"] {
        controls.resume(name);
    }
    let exit = build.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert!(
        !exit.stderr.contains("due to the file descriptor limit"),
        "{}",
        exit.stderr
    );
}

/// An over-budget plan must request directory exclusion before any unit
/// probe. Lower only the child's limit, keeping room for a normal compiler.
#[cfg(target_os = "linux")]
#[cargo_test]
fn descriptor_pressure_precedes_inspection() {
    if !locking_supported() {
        return;
    }
    let mut builder = project().file(
        "Cargo.toml",
        "[workspace]\nmembers=['units/*']\nresolver='2'",
    );
    for i in 0..64 {
        let name = format!("pkg{i}");
        builder = builder
            .file(
                &format!("units/{name}/Cargo.toml"),
                &basic_manifest(&name, "1.0.0"),
            )
            .file(&format!("units/{name}/src/lib.rs"), "");
    }
    let p = builder.build();
    let run = || {
        let mut cmd = limited_cargo(&p, 64);
        cmd.args(&["check", "--workspace", "-v", "-j32", "-Zfine-grain-locking"])
            .env(
                "CARGO_LOG",
                "cargo::util::flock=trace,cargo::compiler::locking=debug",
            )
            .masquerade_as_nightly_cargo(&["fine-grain-locking"]);
        cmd
    };
    for attempt in 0..2 {
        let result = CargoProcess::spawn(run(), &WrapperControls::new()).wait();
        assert!(result.status.success(), "{}", result.stderr);
        assert_eq!(
            result
                .stderr
                .matches("insufficient file descriptors for unit locks")
                .count(),
            1,
            "{}",
            result.stderr
        );
        assert!(
            !result.stderr.contains("probing unit lock"),
            "{}",
            result.stderr
        );
        let (_, retry) = result
            .stderr
            .split_once("build with exclusive directory access")
            .unwrap();
        assert_retry_budget(retry, 64);
        // Only the cold retry has enough ready commands to hit the limit.
        assert_eq!(
            retry.matches("due to the file descriptor limit").count(),
            usize::from(attempt == 0),
            "{retry}"
        );
        assert_eq!(p.glob("target/debug/build/*/*/.lock").count(), 0);
    }
}

/// A unit-only holder would let the retry run while that unit was still
/// in use. Keep a shared directory lock for the lifetime of the peer.
#[cargo_test]
fn exclusive_retry_has_zero_unit_probes() {
    if !locking_supported() {
        return;
    }
    let p = warning_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check -v -Zfine-grain-locking --message-format=json",
        );
        cmd.env("VARIANT", variant).env(
            "CARGO_LOG",
            "cargo::util::flock=trace,cargo::compiler::locking=debug",
        );
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    let warm = foo.snapshot();
    let peer = ReadPeer::lock(&p.build_dir(), &foo);
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "foo");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_for_stderr("waiting for file lock on build directory");
    let stderr = build.stderr();
    assert!(stderr.contains("probing unit lock"), "{stderr}");
    assert!(
        stderr.contains("build with exclusive directory access"),
        "{stderr}"
    );
    assert_eq!(foo.snapshot(), warm);
    assert!(controls.invocations().is_empty());
    // The retry must read the current limit after acquiring its layouts.
    #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
    set_descriptor_limit(&build, 64);
    // The abandoned attempt has dropped all its unit guards.
    drop(peer);
    build.wait_entered("foo");
    assert!(Probe::Exclusive.try_lock(&foo.lock()).is_some());
    foo.assert_invalid();
    controls.resume("foo");
    let CargoExit { status, stderr } = build.wait();
    assert!(status.success(), "{stderr}");
    let (_, replay) = stderr
        .split_once("build with exclusive directory access")
        .unwrap();
    assert!(!replay.contains("probing unit lock"), "{replay}");
    #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
    assert_retry_budget(replay, 64);
    assert_eq!(controls.invocations(), ["foo"]);
    let json = fs::read_to_string(controls.path("stdout")).unwrap();
    assert_eq!(
        json.matches(r#""reason":"build-finished""#).count(),
        1,
        "{json}"
    );
    foo.assert_published();
}

#[cargo_test]
fn finalization_error_fails_the_build() {
    let p = project().file("src/main.rs", "fn main() {}").build();
    fs::create_dir_all(p.build_dir().join("debug/foo.d")).unwrap();
    for locking in [Locking::Directory, Locking::PerUnit] {
        p.cargo("build --message-format=json")
            .args(locking.args())
            .masquerade_as_nightly_cargo(&["fine-grain-locking"])
            .with_status(101)
            .with_stdout_contains(r#"{"reason":"build-finished","success":false}"#)
            .with_stderr_contains("[ERROR] failed to create file `[..]foo.d`")
            .with_stderr_does_not_contain("[FINISHED] [..]")
            .run();
    }
}

/// Planning a dependency of an earlier root must still honor a request
/// to rebuild that dependency as a root in its own right.
#[cargo_test]
fn fix_forces_roots_also_reached_as_dependencies() {
    // Put a consumer on either side of the shared root in package order.
    let mut workspace = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['first','middle','third']\nresolver='2'",
        )
        .file("middle/Cargo.toml", &basic_manifest("middle", "1.0.0"))
        .file("middle/src/lib.rs", "pub fn f() {}");
    for consumer in ["first", "third"] {
        workspace = workspace
            .file(
                format!("{consumer}/Cargo.toml"),
                &format!(
                    "{}\n[dependencies]\nmiddle={{path='../middle'}}",
                    basic_manifest(consumer, "1.0.0")
                ),
            )
            .file(
                format!("{consumer}/src/lib.rs"),
                "pub fn f() { middle::f() }",
            );
    }
    let p = workspace.build();
    p.cargo("check --workspace --lib").run();
    p.cargo("fix --workspace --lib --allow-no-vcs -v")
        .with_stderr_contains("[DIRTY] first [..]: forced")
        .with_stderr_contains("[DIRTY] middle [..]: forced")
        .with_stderr_contains("[DIRTY] third [..]: forced")
        .run();
}

#[cargo_test]
fn fix_has_one_exclusive_attempt() {
    let p = project()
        .file("src/lib.rs", "pub fn value() -> u32 { let mut x = 1; x }")
        .build();
    p.cargo("fix --allow-no-vcs -Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .env("CARGO_LOG", "cargo::util::flock=trace")
        .with_stderr_does_not_contain("probing unit lock")
        .with_stderr_does_not_contain("build with exclusive directory access")
        .run();
    assert_eq!(
        p.read_file("src/lib.rs"),
        "pub fn value() -> u32 { let x = 1; x }"
    );
    assert_eq!(p.glob("target/debug/build/*/*/.lock").count(), 0);
}

/// A replayed warning can fail the build after the queue drains. Switching
/// to a new compilation at that point would lose the denied warning.
#[cargo_test]
fn keep_going_denied_warning_prevents_retry() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['held', 'warn']\nresolver='2'",
        )
        .file("held/Cargo.toml", &basic_manifest("held", "1.0.0"))
        .file("held/src/lib.rs", r#"pub const X: &str = env!("HELD");"#)
        .file("warn/Cargo.toml", &basic_manifest("warn", "1.0.0"))
        .file("warn/src/lib.rs", WARNING_LIB)
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, value: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check --workspace --keep-going -j1 -v -Zfine-grain-locking",
        );
        cmd.env("VARIANT", "same").env("HELD", value);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let held = UnitFiles::find(&p.build_dir(), "held");
    let peer = ReadPeer::lock(&p.build_dir(), &held);
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("CARGO_BUILD_WARNINGS", "deny");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_for_stderr("contention on unit lock");
    drop(peer);
    let CargoExit { status, stderr } = build.wait();
    assert!(!status.success(), "{stderr}");
    assert!(stderr.contains("warnings are denied"), "{stderr}");
    assert!(stderr.contains("unfinished work due to"), "{stderr}");
    assert!(!stderr.contains("Retrying"), "{stderr}");
    assert!(controls.invocations().is_empty(), "{stderr}");
}

/// A peer writing the parent can itself be waiting for the completed
/// dependency. Holding the dependency exclusively must trigger recovery.
#[cargo_test]
fn retained_writer_retries_behind_a_peer_writer() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, value: &str| {
        let mut cmd = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        cmd.env("VARIANT", value);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        use std::os::unix::ffi::OsStrExt;

        // A FIFO supports locks on Linux but keeps this writer ineligible
        // for sharing even on an otherwise supported filesystem.
        let lock = UnitFiles::find(&p.build_dir(), "d").lock();
        fs::remove_file(&lock).unwrap();
        let path = std::ffi::CString::new(lock.as_os_str().as_bytes()).unwrap();
        // SAFETY: path is NUL-terminated and lives through the call.
        let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }
    let parent = UnitFiles::find(&p.build_dir(), "p");
    let controls = WrapperControls::new();
    let mut cmd = check(&controls, "new");
    cmd.env("WRAPPER_PAUSE", "d");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("d");

    // Planning has released the dirty parent. Take it before admission.
    let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let writer = Probe::Exclusive.try_lock(&parent.lock()).unwrap();
    controls.resume("d");
    build.wait_for_stderr("waiting for unit lock");
    build.wait_for_stderr("waiting for file lock on build directory");
    assert_eq!(controls.invocations(), ["d"]);
    drop(writer);
    drop(directory);

    let exit = build.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert_eq!(
        exit.stderr.matches("contention on unit lock").count(),
        1,
        "{}",
        exit.stderr
    );
    assert_eq!(controls.invocations(), ["d", "p"]);
}

/// A completed replacement must invalidate its pending consumer during
/// recovery even if the consumer's old timestamp is in the future.
#[cargo_test]
fn retry_preserves_unresolved_input() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "foo"
            version = "1.0.0"
            edition = "2021"
            [dependencies]
            bar = { path = "bar" }
        "#,
        )
        .file("src/lib.rs", "pub fn value() -> u32 { bar::value() }")
        .file("bar/Cargo.toml", &basic_manifest("bar", "1.0.0"))
        .file("bar/src/lib.rs", "pub fn value() -> u32 { 1 }")
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking")
    };
    check(&WrapperControls::new()).run();
    let parent = UnitFiles::find(&p.build_dir(), "foo");
    p.root().move_into_the_past();
    p.build_dir().move_into_the_past();
    let future = std::time::SystemTime::now() + Duration::from_secs(120);
    fs::set_times(
        parent.timestamp(),
        fs::FileTimes::new().set_modified(future),
    )
    .unwrap();
    p.change_file("bar/src/lib.rs", "pub fn value() -> bool { true }");
    // A reader prevents rebuilding the consumer until Cargo has given up
    // its first attempt. The replacement input is already fresh on retry.
    let reader = ReadPeer::lock(&p.build_dir(), &parent);
    let controls = WrapperControls::new();
    let mut cmd = check(&controls);
    cmd.arg("-Zbuild-analysis")
        .env("CARGO_BUILD_ANALYSIS_ENABLED", "true")
        .masquerade_as_nightly_cargo(&["fine-grain-locking", "build-analysis"]);
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_for_stderr("waiting for file lock on build directory");
    assert_eq!(controls.invocations(), ["bar"]);
    drop(reader);

    let CargoExit { status, stderr } = build.wait();
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(stderr.contains("E0308"), "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("Dirty foo v1.0.0") && line.contains(": forced")),
        "{stderr}"
    );
    assert_eq!(controls.invocations(), ["bar", "foo"]);
    assert_fingerprint_log(serde_json::json!({"bar":"dirty", "foo":"dirty"}));
}

#[cargo_test]
fn skipped_root_is_also_a_compiler_dependency() {
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['a_pm', 'z_app']\nresolver='2'",
        )
        .file(
            "a_pm/Cargo.toml",
            &(basic_manifest("a_pm", "1.0.0") + "\n[lib]\nproc-macro=true\n"),
        )
        .file("a_pm/src/lib.rs", "")
        .file(
            "z_app/Cargo.toml",
            &(basic_manifest("z_app", "1.0.0") + "\n[dependencies]\na_pm={path='../a_pm'}\n"),
        )
        .file("z_app/src/lib.rs", "use a_pm as _;")
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "build --workspace --compile-time-deps -Zunstable-options -Zfine-grain-locking -v",
        );
        cmd.env("CARGO_LOG", "cargo::compiler::locking=trace");
        cmd
    };
    let run = |cmd, controls: &WrapperControls| {
        let exit = CargoProcess::spawn(cmd, controls).wait();
        assert!(exit.status.success(), "{}", exit.stderr);
        assert_eq!(controls.invocations(), ["a_pm"]);
        // The skipped root has no observation to restore, even though
        // the macro dependency is a writer under the same key.
        assert!(!exit.stderr.contains("Retrying"), "{}", exit.stderr);
        assert!(
            !exit.stderr.contains("(released after last use)"),
            "{}",
            exit.stderr
        );
    };
    let controls = WrapperControls::new();
    run(check(&controls), &controls);
    #[cfg(debug_assertions)]
    {
        let controls = WrapperControls::new();
        let mut cmd = check(&controls);
        cmd.env("CARGO_TARGET_DIR", p.root().join("unsupported"))
            .env("__CARGO_TEST_FILE_LOCKING_UNSUPPORTED", ".lock");
        run(cmd, &controls);
    }
}

#[cfg(target_os = "linux")]
fn assert_retry_budget(retry: &str, expected_limit: usize) {
    let budget = retry
        .lines()
        .find(|line| {
            line.contains("unit lock descriptor budget") && budget_field(line, "keys=") == 0
        })
        .unwrap_or_else(|| panic!("no descriptor budget on retry: {retry}"));
    let field = |prefix| budget_field(budget, prefix);
    assert_eq!(field("limit="), expected_limit, "{budget}");
    let available = expected_limit
        .saturating_sub(field("occupied="))
        .saturating_sub(32);
    assert_eq!(
        field("base_workers="),
        (available / 4).min((available + 16) / 8).max(1),
        "{budget}"
    );
}

#[cfg(target_os = "linux")]
fn budget_field(budget: &str, prefix: &str) -> usize {
    budget
        .split_whitespace()
        .find_map(|field| field.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("missing {prefix} in {budget}"))
        .parse()
        .unwrap()
}

#[cfg(target_os = "linux")]
fn limited_cargo(p: &Project, limit: usize) -> Execs {
    let mut cmd = p.process("sh");
    cmd.arg("-c")
        .arg(format!(r#"ulimit -Sn {limit} && exec "$@""#))
        .arg("sh")
        .arg(crate::utils::cargo_exe());
    cmd
}

/// Changes only the child process and preserves the hard limit.
#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn set_descriptor_limit(child: &CargoProcess, soft: libc::rlim_t) {
    let pid = child.child.as_ref().unwrap().id() as libc::pid_t;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: the child is still owned by this test, and both calls use a
    // valid limit pointer with a null pointer for the unused argument.
    unsafe {
        assert_eq!(
            libc::prlimit(pid, libc::RLIMIT_NOFILE, std::ptr::null(), &mut limit),
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        limit.rlim_cur = soft;
        assert_eq!(
            libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, std::ptr::null_mut()),
            0,
            "{}",
            std::io::Error::last_os_error()
        );
    }
}

#[cargo_test]
fn source_cache_publishes_once_on_exclusive_retry() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Registry);
    p.cargo("check -Zfine-grain-locking")
        .env("VARIANT", "source")
        .masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .run();
    let parent = UnitFiles::find(&p.build_dir(), "p");
    let peer = ReadPeer::lock(&p.build_dir(), &parent);
    p.change_file("src/lib.rs", "pub fn updated() {}");
    fs::remove_dir_all(paths::cargo_home().join("registry/cache")).unwrap();
    let mut cmd = p.cargo("check --locked -Zsource-cache -Zfine-grain-locking");
    cmd.masquerade_as_nightly_cargo(&["source-cache", "fine-grain-locking"])
        .env("VARIANT", "source")
        .env("CARGO_LOG", "cargo::util::flock=trace,cargo::shared_storage::source=debug,cargo::ops::resolve=trace");
    let mut build = CargoProcess::spawn(cmd, &WrapperControls::new());
    build.wait_for_stderr("waiting for file lock on build directory");
    assert!(!build.stderr().contains("published source snapshot"));
    drop(peer);
    let CargoExit { status, stderr } = build.wait();
    assert!(status.success(), "{stderr}");
    assert_eq!(stderr.matches("Downloaded d v0.1.0").count(), 1, "{stderr}");
    assert_eq!(
        stderr.matches("published source snapshot").count(),
        2,
        "{stderr}"
    );
    assert_eq!(stderr.matches("previous: graph:").count(), 2, "{stderr}");
}
