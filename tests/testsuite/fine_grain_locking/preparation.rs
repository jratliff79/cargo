//! Command construction is only needed when replay is ruled out.

use super::*;

#[cargo_test]
fn command_setup_follows_reuse_and_precedes_invalidation() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file("src/lib.rs", "")
        .file(
            "tests/ui.rs",
            r#"#[test] fn test() { let _ = env!("VARIANT"); }"#,
        )
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut command = cargo(
            &p,
            &wrapper,
            controls,
            "check --test ui -j1 -v -Zfine-grain-locking",
        );
        command.env("VARIANT", variant);
        command
    };
    check(&WrapperControls::new(), "old").run();
    let marker = marker(&p, "test-integration-test-ui");
    let original = fs::read(&marker).unwrap();
    let tmp = p.build_dir().join("tmp");
    fs::remove_dir(&tmp).unwrap();
    fs::write(&tmp, "not a directory").unwrap();
    // Preparing rustc would create CARGO_TARGET_TMPDIR and fail. A peer
    // hit needs neither the command nor the temporary directory.
    let writer = planning::lock_writer(marker.parent().unwrap().parent().unwrap());
    let controls = WrapperControls::new();
    let mut child = CargoProcess::spawn(check(&controls, "old"), &controls);
    child.wait_for_stderr("waiting for unit lock");
    drop(writer);
    child.wait_success();
    assert!(controls.invocations().is_empty());

    // A real miss surfaces the preparation error before invalidation.
    check(&controls, "new")
        .with_status(101)
        .with_stderr_contains(r#"[ERROR] failed to prepare `foo` (test "ui")"#)
        .with_stderr_contains("  failed to create directory `[ROOT]/foo/target/tmp`")
        .with_stderr_does_not_contain("[CHECKING] foo [..]")
        .run();
    assert_eq!(fs::read(&marker).unwrap(), original);
    assert!(controls.invocations().is_empty());
    fs::remove_file(tmp).unwrap();
    check(&controls, "new").run();
    assert_eq!(controls.invocations(), ["ui"]);
}

/// A failed setup must wake the siblings parked behind the admitted
/// owner even though there will be no worker completion event.
#[cargo_test]
fn deferred_rustdoc_setup_failure_wakes_siblings() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "1.0.0"))
        .file("src/bin/first.rs", "fn main() {}")
        .file("src/bin/second.rs", "fn main() {}")
        .build();
    let doc = |controls: &WrapperControls| {
        let mut cmd = cargo_doc(
            &p,
            controls,
            "doc --no-deps --bins -j2 --keep-going -Zfine-grain-locking",
        );
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"]);
        cmd
    };
    doc(&WrapperControls::new()).run();
    let hashes = [marker(&p, "doc-bin-first"), marker(&p, "doc-bin-second")];
    let saved = hashes.each_ref().map(|path| fs::read(path).unwrap());
    let dir = hashes[0].parent().unwrap().parent().unwrap();
    let writer = planning::lock_writer(dir);
    let controls = WrapperControls::new();
    let mut build = CargoProcess::spawn(doc(&controls), &controls);
    build.wait_for_stderr("waiting for unit lock");
    // Both commands need the same target directory on a miss.
    let docs = p.root().join("target/doc");
    fs::rename(&docs, p.root().join("saved-docs")).unwrap();
    fs::write(&docs, "not a directory").unwrap();
    drop(writer);
    let exit = build.wait();
    assert_eq!(exit.status.code(), Some(101), "{}", exit.stderr);
    for name in ["first", "second"] {
        let message = format!(r#"failed to prepare `foo` (bin "{name}" doc)"#);
        assert!(exit.stderr.contains(&message), "{}", exit.stderr);
    }
    assert!(controls.invocations().is_empty());
    let _writer = planning::lock_writer(dir);
    assert_eq!(saved, hashes.each_ref().map(|path| fs::read(path).unwrap()));
}

#[cargo_test]
fn deferred_script_setup_failure_preserves_the_fingerprint() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            &(basic_manifest("foo", "1.0.0") + "\n[profile.dev]\ntrim-paths='object'\n"),
        )
        .file("src/lib.rs", "")
        .file("build.rs", "fn main() {}")
        .build();
    let check = || {
        let mut cmd = p.cargo("check -Zfine-grain-locking");
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"]);
        cmd
    };
    check().run();
    let hash = marker(&p, "run-build-script-build-script-build");
    let previous = fs::read(&hash).unwrap();
    assert!(is_lower_hex(&previous, 16));

    // The script command needs a remapping that can be joined into
    // CARGO_TRIM_PATHS_REMAP. The compiler accepts the prefix as is.
    let invalid = if cfg!(windows) {
        "bad\"prefix"
    } else {
        "bad:prefix"
    };
    check()
        .env("__CARGO_RUSTC_BOOTSTRAP_WS_REMAP", invalid)
        .with_status(101)
        .with_stderr_contains("[ERROR] failed to prepare `foo` (build script)")
        .with_stderr_contains("  failed to join paths from `$CARGO_TRIM_PATHS_REMAP` together")
        .run();
    assert_eq!(fs::read(&hash).unwrap(), previous);
    check().run();
}

#[cargo_test]
fn dependency_warning_survives_failed_staticlib() {
    let p = project()
        .file(
            "Cargo.toml",
            &(basic_manifest("foo", "1.0.0") + "\n[dependencies]\nbar = { path = 'bar' }"),
        )
        .file("src/main.rs", "fn main() {}")
        .file(
            "bar/Cargo.toml",
            &(basic_manifest("bar", "1.0.0") + "\n[lib]\ncrate-type = ['staticlib']"),
        )
        .file("bar/src/lib.rs", r#"compile_error!("library failed");"#)
        .build();

    // The failure prevents dispatching foo, which owns the warning.
    for locking in [Locking::Directory, Locking::PerUnit] {
        p.cargo("build")
            .args(locking.args())
            .masquerade_as_nightly_cargo(&["fine-grain-locking"])
            .with_status(101)
            .with_stderr_contains("[WARNING] the package `bar` provides no linkable target")
            .with_stderr_contains("[ERROR] library failed")
            .run();
    }
}

#[cargo_test]
fn deferred_error_after_another_job_failed() {
    if !locking_supported() {
        return;
    }
    let p = invalid_test_directory();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &recording_wrapper(),
        &controls,
        "check --workspace --lib --test ui --keep-going -j2 -v -Zfine-grain-locking -Zbuild-analysis",
    );
    cmd.env("WRAPPER_PAUSE", "foo")
        .env("WRAPPER_FAIL", "other")
        .env("CARGO_BUILD_ANALYSIS_ENABLED", "true")
        .masquerade_as_nightly_cargo(&["fine-grain-locking", "build-analysis"]);
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("foo");
    build.wait_for_stderr("could not compile `other`");
    controls.resume("foo");
    let CargoExit { status, stderr } = build.wait();
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(stderr.contains("failed to create directory"), "{stderr}");
    assert!(
        stderr.contains(r#"failed to prepare `foo` (test "ui")"#),
        "{stderr}"
    );
    assert!(!controls.compiled("ui"));
    assert_fingerprint_log(serde_json::json!({"foo":"new", "other":"new", "ui":"new"}));
}

#[cargo_test]
fn deferred_error_waits_for_running_jobs() {
    if !locking_supported() {
        return;
    }
    let p = invalid_test_directory();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &recording_wrapper(),
        &controls,
        "check --workspace --lib --test ui -j2 -v -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "foo,other");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("foo");
    build.wait_entered("other");
    controls.resume("foo");
    build.wait_for_stderr(r#"failed to prepare `foo` (test "ui")"#);

    // The other command still owns its outputs while the queue drains.
    let lock = p
        .glob("target/debug/build/other/*/.lock")
        .next()
        .unwrap()
        .unwrap();
    assert!(Probe::Shared.try_lock(&lock).is_none());
    controls.resume("other");
    let exit = build.wait();
    assert_eq!(exit.status.code(), Some(101), "{}", exit.stderr);
    assert!(!controls.compiled("ui"));
    let _writer = Probe::Exclusive.try_lock(&lock).unwrap();
}

#[cargo_test]
fn forced_setup_is_eager_and_deferred_errors_allow_independent_jobs() {
    use cargo::compiler::UserIntent;
    use cargo::ops::{CompileFilter, CompileOptions, compile};
    use cargo::workspace::Workspace;

    if !locking_supported() {
        return;
    }
    let p = invalid_test_directory();

    // Force the roots through the built-in executor. The integration
    // test's setup must fail before any dependency is built.
    let gctx = crate::config::GlobalContextBuilder::new()
        .cwd(p.root())
        .unstable_flag("fine-grain-locking")
        .build();
    let ws = Workspace::new(&p.root().join("Cargo.toml"), &gctx).unwrap();
    let mut opts = CompileOptions::new(&gctx, UserIntent::Check { test: true }).unwrap();
    opts.filter = CompileFilter::new_all_targets();
    opts.build_config.force_rebuild = true;
    let error = compile(&ws, &opts).err().expect("test setup should fail");
    assert!(
        format!("{error:#}").contains("failed to create directory"),
        "{error:#}"
    );
    let outputs = || p.glob("target/debug/build/foo/*/out/*.rmeta").count();
    assert_eq!(outputs(), 0);

    // A provisional integration test does not need setup until its
    // dependency finishes. Its error must not suppress the other package.
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    cargo(
        &p,
        &wrapper,
        &controls,
        "check --workspace --all-targets --keep-going -j1 -v -Zfine-grain-locking",
    )
    .with_status(101)
    .with_stderr_contains(r#"[ERROR] failed to prepare `foo` (test "ui")"#)
    .with_stderr_contains("  failed to create directory `[ROOT]/foo/target/tmp`")
    .run();
    assert!(controls.compiled("foo"));
    assert!(outputs() > 0);
    assert!(!controls.compiled("ui"));
    assert!(controls.compiled("other"));
}

fn invalid_test_directory() -> Project {
    let p = project()
        .file(
            "Cargo.toml",
            &(basic_manifest("foo", "1.0.0") + "\n[workspace]\nmembers=['other']\n"),
        )
        .file("src/lib.rs", "")
        .file("tests/ui.rs", "#[test] fn test() {}")
        .file("other/Cargo.toml", &basic_manifest("other", "1.0.0"))
        .file("other/src/lib.rs", "")
        .build();
    fs::create_dir_all(p.build_dir()).unwrap();
    fs::write(p.build_dir().join("tmp"), "not a directory").unwrap();
    p
}

#[cargo_test]
fn script_and_rustdoc_commands_are_built_only_on_misses() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\ninclude=['src/**', 'build.rs']",
                basic_manifest("foo", "0.1.0")
            ),
        )
        .file("src/lib.rs", r#"pub const VALUE: &str = env!("VALUE");"#)
        .file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo:rustc-env=VALUE=ok");
                println!("cargo:rerun-if-env-changed=WATCH");
            }
        "#,
        )
        .build();
    let wrapper = recording_wrapper();
    let doc = |controls: &WrapperControls, watch: &str| {
        let mut command = cargo(
            &p,
            &wrapper,
            controls,
            "doc --no-deps -j1 -v -Zfine-grain-locking",
        );
        command
            .env("WATCH", watch)
            .env("CARGO_LOG", "cargo::compiler=debug");
        command
    };
    doc(&WrapperControls::new(), "old").run();
    let blocked = |name: &str, watch: &str| {
        let path = marker(&p, name);
        let writer = planning::lock_writer(path.parent().unwrap().parent().unwrap());
        let controls = WrapperControls::new();
        let mut child = CargoProcess::spawn(doc(&controls, watch), &controls);
        child.wait_for_stderr("waiting for unit lock");
        drop(writer);
        let CargoExit { status, stderr } = child.wait();
        assert!(status.success(), "{stderr}");
        stderr
    };
    let run = "run-build-script-build-script-build";
    let log = blocked(run, "old");
    assert!(!log.contains("preparing build script command"), "{log}");
    // Even with the same inputs, a busy HTML unit may have written
    // to another target directory. Prepare its command exactly once.
    let log = blocked("doc-lib-foo", "old");
    assert_eq!(log.matches("preparing rustdoc command").count(), 1, "{log}");
    let log = blocked(run, "new");
    assert_eq!(
        log.matches("preparing build script command").count(),
        1,
        "{log}"
    );
    assert_eq!(log.matches("preparing rustdoc command").count(), 1, "{log}");
}

fn marker(p: &Project, name: &str) -> PathBuf {
    p.glob(&format!("target/debug/build/foo/*/fingerprint/{name}"))
        .next()
        .unwrap()
        .unwrap()
}
