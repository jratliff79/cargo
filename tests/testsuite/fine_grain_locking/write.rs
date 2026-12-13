//! Invalidation, publication and interruption of unit writes.

use super::*;

/// The file of a dependency that a test prevents Cargo from changing.
#[derive(Clone, Copy, Debug)]
enum Obstruction {
    FingerprintHash,
    MessageCache,
    OutputHash,
}

#[cargo_test]
fn denied_warning_survives_waiter() {
    if !locking_supported() {
        return;
    }
    let p = warning_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut execs = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        execs
            .env("VARIANT", variant)
            .env("CARGO_BUILD_WARNINGS", "deny");
        execs
    };

    let controls = WrapperControls::new();
    check(&controls, "old")
        .with_status(101)
        .with_stderr_contains("[ERROR] warnings are denied by `build.warnings` configuration")
        .run();
    assert!(controls.compiled("foo"));
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    let warm = foo.snapshot();

    let reader = UnitReader::lock(&foo.lock());
    let controls = WrapperControls::new();
    let mut writer = CargoProcess::spawn(check(&controls, "new"), &controls);
    writer.wait_for_stderr("Checking foo");
    writer.assert_running();
    assert!(controls.invocations().is_empty());
    writer.kill();
    drop(reader);
    assert_eq!(foo.snapshot(), warm);

    // The previous result is still fresh and still denied.
    let controls = WrapperControls::new();
    check(&controls, "old")
        .with_status(101)
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[WARNING] unused variable: `unused`
...
[ERROR] `foo` (lib) generated 1 warning[..]
[ERROR] warnings are denied by `build.warnings` configuration

"#]])
        .run();
    assert!(controls.invocations().is_empty());
}

#[cargo_test]
fn failed_body_skips_publication() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = registry_project();
        let check = |controls: &WrapperControls, variant: &str| {
            let mut execs = cargo(&p, &wrapper, controls, "check -Zshared-object-storage");
            execs.args(locking.args()).env("VARIANT", variant);
            execs
        };

        check(&WrapperControls::new(), "old").run();
        let bar = UnitFiles::find(&p.build_dir(), "bar");

        clear_build_index();
        let controls = WrapperControls::new();
        check(&controls, "new")
            .env("WRAPPER_FAIL", "bar")
            .with_status(101)
            .with_stderr_contains("wrapper failed to compile bar")
            .run();
        assert!(controls.compiled("bar"), "{locking:?}");
        bar.assert_invalid();
        assert!(!exists(&bar.output_hash()));
        assert!(build_manifests().is_empty(), "{locking:?}");

        let controls = WrapperControls::new();
        check(&controls, "new").run();
        assert!(controls.compiled("bar"));
        bar.assert_published();
        let hash = reference_to_existing_object(&bar);
        assert_eq!(build_manifests(), [[hash]], "{locking:?}");
    }
}

fn failed_cleanup(wrapper: &Path, locking: Locking, obstruction: Obstruction) {
    Package::new("bar", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn f() -> &'static str { env!("VARIANT") }"#,
        )
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["app", "indep"]
            "#,
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                edition = "2015"

                [dependencies]
                bar = "0.1.0"
            "#,
        )
        .file("app/src/lib.rs", "pub fn f() -> &'static str { bar::f() }")
        .file("indep/Cargo.toml", &basic_manifest("indep", "0.1.0"))
        .file(
            "indep/src/lib.rs",
            r#"pub fn f() -> &'static str { env!("VARIANT") }"#,
        )
        .build();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut execs = cargo(
            &p,
            &wrapper,
            controls,
            "check --workspace --keep-going -j1 -Zshared-object-storage",
        );
        execs.args(locking.args()).env("VARIANT", variant);
        execs
    };

    check(&WrapperControls::new(), "old").run();
    let bar = UnitFiles::find(&p.build_dir(), "bar");
    fs::write(bar.message_cache(), "old diagnostics").unwrap();
    let obstructed = match obstruction {
        Obstruction::FingerprintHash => bar.fingerprint_hash(),
        Obstruction::MessageCache => bar.message_cache(),
        Obstruction::OutputHash => bar.output_hash(),
    };
    fs::remove_file(&obstructed).unwrap();
    fs::create_dir(&obstructed).unwrap();

    let file_name = obstructed.file_name().unwrap().to_str().unwrap();
    let expected_error = match obstruction {
        Obstruction::FingerprintHash => format!("[ERROR] failed to write `[..]/{file_name}`"),
        Obstruction::MessageCache | Obstruction::OutputHash => {
            format!("[ERROR] failed to remove file `[..]/{file_name}`")
        }
    };
    let controls = WrapperControls::new();
    check(&controls, "new")
        .with_status(101)
        .with_stderr_contains(expected_error)
        .run();
    let context = format!("{locking:?} {obstruction:?}");
    assert!(!controls.compiled("bar"), "{context}");
    match (locking, obstruction) {
        // Planning fails before any job runs.
        (Locking::Directory, Obstruction::FingerprintHash) => {
            assert!(!controls.compiled("indep"), "{context}")
        }
        _ => assert!(controls.compiled("indep"), "{context}"),
    }
    match obstruction {
        Obstruction::FingerprintHash => {
            assert!(exists(&bar.message_cache()), "{context}");
            assert!(exists(&bar.output_hash()), "{context}");
        }
        Obstruction::MessageCache => {
            bar.assert_invalid();
            assert!(exists(&bar.output_hash()), "{context}");
        }
        Obstruction::OutputHash => {
            bar.assert_invalid();
            assert!(!exists(&bar.message_cache()), "{context}");
        }
    }

    fs::remove_dir(&obstructed).unwrap();
    let controls = WrapperControls::new();
    check(&controls, "new").run();
    assert!(controls.compiled("bar"), "{context}");
    bar.assert_published();
}

#[cargo_test]
fn failed_cleanup_stops_before_command() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        for obstruction in [
            Obstruction::FingerprintHash,
            Obstruction::MessageCache,
            Obstruction::OutputHash,
        ] {
            failed_cleanup(&wrapper, locking, obstruction);
        }
    }
}

#[cargo_test]
fn integrated_fingerprint_publication() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file(
                "Cargo.toml",
                r#"
                    [workspace]
                    members = ["app", "foo"]
                "#,
            )
            .file(
                "app/Cargo.toml",
                r#"
                    [package]
                    name = "app"
                    edition = "2015"

                    [dependencies]
                    foo = { path = "../foo" }
                "#,
            )
            .file("app/src/lib.rs", "pub const VALUE: &str = foo::VALUE;")
            .file("foo/Cargo.toml", &basic_manifest("foo", "0.1.0"))
            .file(
                "foo/build.rs",
                r#"
                    fn main() {
                        let selected = std::fs::read_to_string("selector").unwrap();
                        let selected = selected.trim();
                        println!("cargo::rerun-if-changed=selector");
                        println!("cargo::rerun-if-changed={selected}");
                        let value = std::fs::read_to_string(selected).unwrap();
                        println!("cargo::rustc-env=VALUE={}", value.trim());
                    }
                "#,
            )
            .file(
                "foo/src/lib.rs",
                r#"pub const VALUE: &str = env!("VALUE");"#,
            )
            .file("foo/selector", "a.txt")
            .file("foo/a.txt", "a")
            .file("foo/b.txt", "b")
            .build();
        let check = || {
            let controls = WrapperControls::new();
            let mut execs = cargo(&p, &wrapper, &controls, "check --workspace");
            execs.args(locking.args());
            execs.run();
            let mut compiled = controls.invocations();
            compiled.sort();
            compiled
        };
        let change_file = |path: &str, contents: &str| {
            p.root().move_into_the_past();
            p.build_dir().move_into_the_past();
            p.change_file(path, contents);
        };

        assert_eq!(check(), ["app", "build_script_build", "foo"]);

        // The script now tracks `b.txt`, and its dependents see its new output.
        change_file("foo/selector", "b.txt");
        assert_eq!(check(), ["app", "foo"], "{locking:?}");
        assert!(check().is_empty(), "{locking:?}");

        change_file("foo/b.txt", "changed");
        assert_eq!(check(), ["app", "foo"], "{locking:?}");

        // `a.txt` is no longer tracked.
        change_file("foo/a.txt", "changed");
        assert!(check().is_empty(), "{locking:?}");
    }
}

#[cargo_test]
fn interrupted_dependency_rechecks_parent() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "p"
                version = "0.1.0"
                edition = "2015"

                [dependencies]
                d = { path = "d" }
            "#,
        )
        .file("src/lib.rs", "pub fn g() -> u32 { d::f() }")
        .file("d/Cargo.toml", &basic_manifest("d", "0.1.0"))
        .file("d/src/lib.rs", "pub fn f() -> u32 { 1 }")
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        cargo(&p, &wrapper, controls, "check -j1 -Zfine-grain-locking")
    };

    check(&WrapperControls::new()).run();
    let parent = UnitFiles::find(&p.build_dir(), "p");
    let dependency = UnitFiles::find(&p.build_dir(), "d");

    p.root().move_into_the_past();
    p.build_dir().move_into_the_past();
    p.change_file("d/src/lib.rs", "pub fn f() -> bool { true }");
    let parent_warm = parent.snapshot();
    let modified = |path: PathBuf| fs::metadata(path).unwrap().modified().unwrap();
    let previous_publication = modified(dependency.fingerprint_hash());

    // Stop after `d` is published, while `p` waits for its lock.
    let reader = UnitReader::lock(&parent.lock());
    let controls = WrapperControls::new();
    let mut build = CargoProcess::spawn(check(&controls), &controls);
    build.wait_for_stderr("Checking p");
    build.wait_until("publication of `d`", || {
        let fingerprint_hash = fs::read(dependency.fingerprint_hash()).unwrap();
        is_lower_hex(&fingerprint_hash, 16)
            && modified(dependency.fingerprint_hash()) > previous_publication
    });
    assert_eq!(controls.invocations(), ["d"]);
    build.kill();
    drop(reader);
    assert_eq!(parent.snapshot(), parent_warm);
    assert!(modified(dependency.timestamp()) > modified(parent.timestamp()));

    let controls = WrapperControls::new();
    check(&controls)
        .with_status(101)
        .with_stderr_contains("error[E0308]: mismatched types")
        .run();
    assert!(controls.compiled("p"));
}

fn intervening_publication(kind: DependencyKind) {
    let p = parent_and_dependency_project(kind);
    let wrapper = recording_wrapper();
    let build_dir = p.root().join("shared-build-dir");
    let check = |controls: &WrapperControls, target_dir: &str| {
        let mut execs = cargo(
            &p,
            &wrapper,
            controls,
            "check -v -j1 -Zfine-grain-locking -Zshared-object-storage",
        );
        execs
            .env("CARGO_BUILD_BUILD_DIR", &build_dir)
            .env("CARGO_TARGET_DIR", p.root().join(target_dir))
            .env("VARIANT", "new");
        execs
    };

    check(&WrapperControls::new(), "target-warm")
        .env("VARIANT", "old")
        .run();
    let d = UnitFiles::find(&build_dir, "d");
    let warm = d.snapshot();
    match kind {
        DependencyKind::Path => assert!(warm.message_cache.is_some()),
        DependencyKind::Registry => _ = reference_to_existing_object(&d),
    }

    // Both writers finish planning before either may write `d`.
    let reader = UnitReader::lock(&d.lock());
    let spawn = |target_dir: &str| {
        let controls = WrapperControls::new();
        let mut execs = check(&controls, target_dir);
        execs.env("WRAPPER_PAUSE", "d,p");
        CargoProcess::spawn(execs, &controls)
    };
    let mut first = spawn("target-first");
    let mut second = spawn("target-second");
    first.wait_for_stderr("Checking d");
    second.wait_for_stderr("Checking d");
    assert_eq!(d.snapshot(), warm);
    assert!(!first.controls.compiled("d") && !second.controls.compiled("d"));
    drop(reader);

    // The writer that acquires `d` first publishes it and stops at `p`.
    let first_controls = first.controls.clone();
    let second_controls = second.controls.clone();
    first.wait_until("a writer to enter `d`", || {
        first_controls.entered("d") || second_controls.entered("d")
    });
    let [mut winner, mut loser] = if first.controls.entered("d") {
        [first, second]
    } else {
        [second, first]
    };
    winner.controls.resume("d");
    // A conversion can let the next writer in before the first
    // reacquires shared access. In that case the first build cannot
    // advance to its parent while the second wrapper is paused.
    let controls = winner.controls.clone();
    winner.wait_until("a reader or the next writer", || {
        controls.entered("p") || loser.controls.entered("d")
    });
    if loser.controls.entered("d") {
        winner.kill();
    } else {
        d.assert_published();
        #[cfg(target_os = "linux")]
        {
            // The writer keeps the completed dependency locked for reading.
            assert!(Probe::Shared.try_lock(&d.lock()).is_some());
            assert!(Probe::Exclusive.try_lock(&d.lock()).is_none());
        }
        match kind {
            DependencyKind::Path => assert!(exists(&d.message_cache())),
            DependencyKind::Registry => _ = reference_to_existing_object(&d),
        }
        loser.assert_running();
        assert!(!loser.controls.compiled("d"));
        winner.controls.resume("p");
        winner.wait_success();
    }

    // The other writer invalidates what was published in the meantime.
    loser.wait_entered("d");
    d.assert_invalid();
    assert!(!exists(&d.message_cache()));
    assert!(!exists(&d.output_hash()));

    // Publishing fails if the fingerprint cannot be written.
    fs::remove_file(d.fingerprint_hash()).unwrap();
    fs::create_dir(d.fingerprint_hash()).unwrap();
    loser.controls.resume("d");
    let CargoExit { status, stderr } = loser.wait();
    assert!(!status.success());
    assert!(stderr.contains("failed to write"), "{stderr}");
    fs::remove_dir(d.fingerprint_hash()).unwrap();
    assert!(!exists(&d.fingerprint_hash()));
    if let DependencyKind::Registry = kind {
        // The new reference is never registered, and the next writer removes it.
        _ = reference_to_existing_object(&d);
    }

    let controls = WrapperControls::new();
    check(&controls, "target-retry").run();
    assert!(controls.compiled("d"));
    d.assert_published();
    let controls = WrapperControls::new();
    check(&controls, "target-retry").run();
    assert!(controls.invocations().is_empty());
}

#[cargo_test]
fn interrupted_dependency_preserves_unclaimed_unit_files() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = parent_and_dependency_project(DependencyKind::Path);
        p.change_file(
            "src/lib.rs",
            "pub fn g() -> &'static str { let unused = 1; d::f() }",
        );
        let check = |controls: &WrapperControls, variant: &str| {
            let mut execs = cargo(&p, &wrapper, controls, "check -j1");
            execs.args(locking.args()).env("VARIANT", variant);
            execs
        };

        check(&WrapperControls::new(), "old").run();
        let parent = UnitFiles::find(&p.build_dir(), "p");
        let dependency = UnitFiles::find(&p.build_dir(), "d");
        let parent_warm = parent.snapshot();
        assert!(parent_warm.message_cache.is_some());

        let assert_interrupted = || {
            // The claimed dependency is invalid.
            dependency.assert_invalid();
            let parent_now = parent.snapshot();
            assert_eq!(parent_now.message_cache, parent_warm.message_cache);
            match locking {
                Locking::Directory => parent.assert_invalid(),
                Locking::PerUnit => assert_eq!(parent_now, parent_warm),
            }
        };

        let controls = WrapperControls::new();
        let mut build = {
            let mut execs = check(&controls, "new");
            execs.env("WRAPPER_PAUSE", "d");
            CargoProcess::spawn(execs, &controls)
        };
        build.wait_entered("d");
        assert_interrupted();

        // Stop compiling `d` while Cargo is still running.
        controls.abort("d");
        wait_for("the wrapper of `d` to stop", || controls.stopped("d"));
        let CargoExit { status, stderr } = build.wait();
        assert!(!status.success(), "{locking:?}:\n{stderr}");
        assert_eq!(controls.invocations(), ["d"], "{locking:?}");
        assert_interrupted();

        let controls = WrapperControls::new();
        check(&controls, "new").run();
        assert!(controls.compiled("d") && controls.compiled("p"));
    }
}

#[cargo_test]
fn overridden_build_script_publishes_fingerprint() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file(
                "Cargo.toml",
                r#"
                    [package]
                    name = "foo"
                    version = "0.1.0"
                    edition = "2015"
                    links = "native"
                    build = "build.rs"
                "#,
            )
            .file("build.rs", r#"fn main() { panic!("overridden"); }"#)
            .file("src/lib.rs", r#"pub const VALUE: &str = env!("VALUE");"#)
            .build();
        let target = cargo_test_support::rustc_host();
        let check = |value: &str| {
            let controls = WrapperControls::new();
            let mut execs = cargo(&p, &wrapper, &controls, "check");
            execs
                .args(locking.args())
                .arg("--config")
                .arg(format!("target.{target}.native.rustc-env.VALUE='{value}'"));
            execs.run();
            controls.invocations()
        };

        assert_eq!(check("one"), ["foo"], "{locking:?}");
        assert!(check("one").is_empty(), "{locking:?}");
        assert_eq!(check("two"), ["foo"], "{locking:?}");
        assert!(check("two").is_empty(), "{locking:?}");
    }
}

#[cargo_test]
fn read_only_diagnostic_cache_can_be_replaced() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = warning_project();
        let check = |variant: &str| {
            let controls = WrapperControls::new();
            cargo(&p, &wrapper, &controls, "check")
                .args(locking.args())
                .env("VARIANT", variant)
                .run();
            assert!(controls.compiled("foo"));
        };
        check("old");
        let cache = UnitFiles::find(&p.build_dir(), "foo").message_cache();
        let mut permissions = fs::metadata(&cache).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&cache, permissions).unwrap();

        check("new");
        assert!(!fs::read(cache).unwrap().is_empty());
    }
}

#[cargo_test]
fn waiting_writer_invalidates_intervening_publication() {
    if !locking_supported() {
        return;
    }
    intervening_publication(DependencyKind::Path);
}

#[cargo_test]
fn waiting_writer_invalidates_intervening_storage_publication() {
    if !locking_supported() {
        return;
    }
    intervening_publication(DependencyKind::Registry);
}

#[cargo_test]
fn waiting_writer_preserves_unit_files() {
    if !locking_supported() {
        return;
    }
    let p = warning_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut execs = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        execs.env("VARIANT", variant);
        execs
    };

    check(&WrapperControls::new(), "old").run();
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    let warm = foo.snapshot();
    assert!(warm.message_cache.is_some());

    // A writer waiting for the unit leaves its files alone.
    let reader = UnitReader::lock(&foo.lock());
    let controls = WrapperControls::new();
    let mut writer = CargoProcess::spawn(check(&controls, "new"), &controls);
    writer.wait_for_stderr("Checking foo");
    writer.assert_running();
    assert_eq!(foo.snapshot(), warm);
    assert!(controls.invocations().is_empty());
    writer.kill();
    drop(reader);
    assert_eq!(foo.snapshot(), warm);

    // Once the writer holds the unit, it invalidates it before compiling.
    let reader = UnitReader::lock(&foo.lock());
    let controls = WrapperControls::new();
    let mut writer = {
        let mut execs = check(&controls, "new");
        execs.env("WRAPPER_PAUSE", "foo");
        CargoProcess::spawn(execs, &controls)
    };
    writer.wait_for_stderr("Checking foo");
    assert_eq!(foo.snapshot(), warm);
    drop(reader);
    writer.wait_entered("foo");
    assert!(Probe::Shared.try_lock(&foo.lock()).is_none());
    foo.assert_invalid();
    assert!(!exists(&foo.message_cache()));
    controls.resume("foo");
    writer.wait_success();
    assert!(Probe::Exclusive.try_lock(&foo.lock()).is_some());
    foo.assert_published();
    assert!(exists(&foo.message_cache()));

    let controls = WrapperControls::new();
    check(&controls, "new")
        .with_stderr_data(str![[r#"
[FRESH] foo v0.0.1 ([ROOT]/foo)
[WARNING] unused variable: `unused`
...
[WARNING] `foo` (lib) generated 1 warning[..]
[FINISHED] `dev` profile [unoptimized + [..] debuginfo] target(s) in [ELAPSED]s

"#]])
        .run();
    assert!(controls.invocations().is_empty());
}
