//! A busy planning probe must neither authorize reads nor block other branches.

use super::*;

const CHECK: &str = "check --workspace -v -Zfine-grain-locking -Zmtime-on-use";

#[cargo_test]
fn busy_script_compiler_prepares_output_at_admission() {
    if !locking_supported() {
        return;
    }
    let p = script_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, watch: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check -p foo -v -Zfine-grain-locking",
        );
        cmd.env("WATCH", watch);
        cmd
    };
    check(&WrapperControls::new(), "FIRST").run();
    let hash = p
        .glob("target/debug/build/foo/*/fingerprint/build-script-build-script-build")
        .next()
        .unwrap()
        .unwrap();
    let dir = hash.parent().unwrap().parent().unwrap();
    // Leave the run's previous output in place, but start the script
    // compilation with only the lock file, as on a cold build.
    fs::remove_dir_all(dir).unwrap();
    fs::create_dir(dir).unwrap();
    File::create(dir.join(".lock")).unwrap();
    let writer = lock_writer(dir);
    let controls = WrapperControls::new();
    let mut child = CargoProcess::spawn(check(&controls, "SECOND"), &controls);
    child.wait_for_stderr("waiting for unit lock");
    assert!(!exists(&dir.join("out")));
    assert!(!exists(&dir.join("fingerprint")));
    drop(writer);
    let exit = child.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert!(controls.compiled("build_script_build"));
    assert!(is_lower_hex(&fs::read(hash).unwrap(), 16));
    assert!(!exit.stderr.contains("Retrying"), "{}", exit.stderr);
    assert_eq!(
        exit.stderr.matches("build_script_build`").count(),
        1,
        "{}",
        exit.stderr
    );
    assert!(
        fs::read_to_string(script_dir(&p).join("run/stdout"))
            .unwrap()
            .contains("rerun-if-env-changed=SECOND")
    );
    let warm = WrapperControls::new();
    check(&warm, "SECOND").run();
    assert!(warm.invocations().is_empty());
}

#[cargo_test]
fn busy_doctest_needs_no_dep_info() {
    if !locking_supported() {
        return;
    }
    let p = project().file("src/lib.rs", "pub fn example() {}").build();
    p.cargo("doc -Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .run();
    // The doctest shares the documentation directory but produces no
    // output there. It can finish while another process holds the writer.
    let locks = p
        .glob("target/debug/build/foo/*/.lock")
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let [lock] = locks.as_slice() else {
        panic!("expected one documentation lock, found {locks:?}");
    };
    let _directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let writer = lock_writer(lock.parent().unwrap());
    let controls = WrapperControls::new();
    let mut cmd = p.cargo("test --doc -Zfine-grain-locking");
    cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .env("CARGO_LOG", "cargo::util::flock=trace");
    let exit = CargoProcess::spawn(cmd, &controls).wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert!(
        log_contains(&exit.stderr, lock.to_str().unwrap()),
        "{}",
        exit.stderr
    );
    drop(writer);
    // A readable doctest produces no dep-info either.
    p.cargo("test --doc -Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .env("CARGO_LOG", "cargo::compiler::output_depinfo=debug")
        .with_stderr_does_not_contain("[..]can't find dep_info[..]")
        .run();
}

#[cargo_test]
fn busy_override_never_runs_script() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    let p = script_project();
    let check = |controls: &WrapperControls, value: &str| {
        let mut cmd = cargo(&p, &wrapper, controls, CHECK);
        let host = cargo_test_support::rustc_host();
        cmd.arg("--config")
            .arg(format!("target.{host}.native.rustc-env.VALUE='{value}'"));
        cmd
    };
    check(&WrapperControls::new(), "one").run();
    p.change_file(
        "src/lib.rs",
        r#"const _: () = assert!(matches!(env!("VALUE").as_bytes(), b"two"));"#,
    );
    let controls = WrapperControls::new();
    let stderr = while_writing(
        &p,
        &script_dir(&p),
        &controls,
        check(&controls, "two"),
        |_| {},
    );
    assert!(
        !stderr.contains("reading previous build script output"),
        "{stderr}"
    );
    assert!(controls.compiled("foo"));
    let warm = WrapperControls::new();
    check(&warm, "two").run();
    assert!(warm.invocations().is_empty());

    // An override has no invocation timestamp. Its configured value is
    // part of the fingerprint even when the run's lock was busy.
    let repeat = WrapperControls::new();
    while_writing(&p, &script_dir(&p), &repeat, check(&repeat, "two"), |_| {});
    assert_eq!(repeat.invocations(), ["other"]);
}

/// A busy run with unknown directives may later turn out to watch the
/// entire package. The first run and subsequent builds must agree on that.
#[cargo_test]
fn busy_script_without_directives_tracks_package_changes() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    let p = script_project();
    p.change_file("src/lib.rs", "");
    p.change_file("input", "first");
    p.change_file(
        "build.rs",
        r#"
        fn main() {
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            std::fs::copy("input", out.join("copy")).unwrap();
        }
    "#,
    );
    let check = |controls: &WrapperControls| cargo(&p, &wrapper, controls, CHECK);
    check(&WrapperControls::new()).run();
    let dir = script_dir(&p);
    let read = || fs::read_to_string(dir.join("out/copy")).unwrap();
    assert_eq!(read(), "first");
    p.root().move_into_the_past();
    p.change_file("input", "second");
    let controls = WrapperControls::new();
    let log = while_writing(&p, &dir, &controls, check(&controls), |_| {});
    assert!(log.contains("old local fingerprints deps"), "{log}");
    assert_eq!(read(), "second");
    let warm = WrapperControls::new();
    check(&warm).run();
    assert!(warm.invocations().is_empty());

    p.root().move_into_the_past();
    p.change_file("input", "third");
    check(&WrapperControls::new()).run();
    assert_eq!(read(), "third");
}

#[cargo_test]
fn recursive_busy_input_has_no_reads() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["other", "middle", "leaf"]
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            middle = { path = "middle" }
            leaf = { path = "leaf" }
        "#,
        )
        .file("src/lib.rs", "pub use middle::VALUE;")
        .file("other/Cargo.toml", &basic_manifest("other", "0.1.0"))
        .file("other/src/lib.rs", "")
        .file(
            "middle/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nleaf = {{ path = '../leaf' }}",
                basic_manifest("middle", "0.1.0")
            ),
        )
        .file(
            "middle/src/lib.rs",
            "extern crate leaf; pub use leaf::VALUE;",
        )
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "0.1.0"))
        .file("leaf/src/lib.rs", "pub const VALUE: u32 = 1;")
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| cargo(&p, &wrapper, controls, CHECK);
    check(&WrapperControls::new()).run();
    let leaf = UnitFiles::find(&p.build_dir(), "leaf");
    let controls = WrapperControls::new();
    while_writing(&p, &leaf.unit_dir, &controls, check(&controls), |log| {
        // The consumer may itself have recorded paths into the producer.
        // Only the independent crate can check its inputs at this point.
        let mut checked = log.lines().filter(|line| line.contains("mtime for "));
        assert!(
            checked.next().is_some_and(|line| line.contains("other")),
            "{log}"
        );
        assert!(checked.next().is_none(), "{log}");
        // A failed peer leaves no valid result. The follower must
        // rebuild the leaf even though its source has not changed.
        fs::remove_file(leaf.fingerprint_hash()).unwrap();
    });
    for name in ["leaf", "middle", "app", "other"] {
        assert!(controls.compiled(name), "{:?}", controls.invocations());
    }
    let warm = WrapperControls::new();
    check(&warm).run();
    assert!(warm.invocations().is_empty());
}

#[cargo_test]
fn script_snapshot_requires_run_guard() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    let p = script_project();
    let check = |controls: &WrapperControls, watch: &str, value: &str| {
        let mut cmd = cargo(&p, &wrapper, controls, CHECK);
        cmd.env("WATCH", watch).env("SECOND", value);
        cmd
    };
    check(&WrapperControls::new(), "FIRST", "one").run();
    let dir = script_dir(&p);
    // The peer has moved the previous run aside. Even preparing the run
    // directory would fail until publication is complete.
    let run = dir.join("run");
    let saved = dir.join("saved");
    fs::rename(&run, &saved).unwrap();
    fs::write(&run, "incomplete").unwrap();
    let controls = WrapperControls::new();
    let stderr = while_writing(
        &p,
        &dir,
        &controls,
        check(&controls, "SECOND", "two"),
        |_| {
            fs::remove_file(&run).unwrap();
            fs::rename(&saved, &run).unwrap();
        },
    );
    // Inspect the peer's publication once as a reader. After rejecting
    // the changed directives, refresh them under the newly acquired writer.
    assert_eq!(
        stderr
            .matches("reading previous build script output")
            .count(),
        2,
        "{stderr}"
    );
    assert!(
        fs::read_to_string(run.join("stdout"))
            .unwrap()
            .contains("rerun-if-env-changed=SECOND")
    );
    let warm = WrapperControls::new();
    check(&warm, "SECOND", "two").run();
    assert!(warm.invocations().is_empty());
    let changed = WrapperControls::new();
    check(&changed, "SECOND", "three").run();
    assert!(changed.compiled("foo"));
}

#[cargo_test]
fn compatible_busy_script_replays_directives_once() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    let p = script_project();
    let check = |controls: &WrapperControls| {
        let mut cmd = cargo(&p, &wrapper, controls, CHECK);
        cmd.env("WATCH", "SECOND").env("SECOND", "two");
        cmd
    };
    check(&WrapperControls::new()).run();
    let dir = script_dir(&p);
    let stdout = dir.join("run/stdout");
    stdout.move_into_the_past();
    let modified = || fs::metadata(&stdout).unwrap().modified().unwrap();
    let previous = modified();
    // The consumer needs the script's rustc-env output when compiled.
    let consumer = UnitFiles::find(&p.build_dir(), "foo");
    fs::remove_file(consumer.fingerprint_hash()).unwrap();
    let controls = WrapperControls::new();
    let stderr = while_writing(&p, &dir, &controls, check(&controls), |_| {});
    assert_eq!(modified(), previous, "{stderr}");
    assert!(controls.compiled("foo"), "{stderr}");
    assert_eq!(
        stderr
            .matches("reading previous build script output")
            .count(),
        1,
        "{stderr}"
    );
}

/// An available script publication can be replayed without waiting for
/// an independent compiler to return the only job slot.
#[cargo_test]
fn script_replay_needs_no_free_job_slot() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    let p = script_project();
    let check = |controls: &WrapperControls| {
        let mut cmd = cargo(&p, &wrapper, controls, CHECK);
        cmd.env("WATCH", "SECOND").env("SECOND", "two");
        cmd
    };
    check(&WrapperControls::new()).run();
    let other = UnitFiles::find(&p.build_dir(), "other");
    fs::remove_file(other.fingerprint_hash()).unwrap();
    let writer = lock_writer(&script_dir(&p));

    let controls = WrapperControls::new();
    let mut cmd = check(&controls);
    cmd.arg("-j1")
        .env("WRAPPER_PAUSE", "other")
        .env("CARGO_LOG", "cargo::compiler::fingerprint=debug");
    let mut child = CargoProcess::spawn(cmd, &controls);
    child.wait_for_stderr("waiting for unit lock");
    child.wait_entered("other");
    drop(writer);
    child.wait_for_stderr("reusing concurrent output");
    controls.resume("other");
    child.wait_success();
}

/// A readable but incompatible script remains blocked by the same reader
/// through the final conflict check. Its protected marker never changes.
#[cargo_test]
fn unchanged_rejected_script_is_parsed_once() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    let p = script_project();
    let check = |controls: &WrapperControls, value: &str| {
        let mut cmd = cargo(&p, &wrapper, controls, CHECK);
        cmd.env("WATCH", "FIRST").env("FIRST", value);
        cmd
    };
    // The old result is either readable at planning or first observed
    // after a busy probe. In either case the rejected publication should
    // be parsed just once while waiting for an exclusive lock.
    for access in [Probe::Shared, Probe::Exclusive] {
        check(&WrapperControls::new(), "old").run();
        fs::remove_file(UnitFiles::find(&p.build_dir(), "other").fingerprint_hash()).unwrap();
        let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
        let lock = script_dir(&p).join(".lock");
        let guard = access.try_lock(&lock).unwrap();
        let controls = WrapperControls::new();
        let mut cmd = check(&controls, "new");
        cmd.arg("-j1").env("WRAPPER_PAUSE", "other").env(
            "CARGO_LOG",
            "cargo::compiler::custom_build=debug,cargo::util::flock=trace",
        );
        let mut build = CargoProcess::spawn(cmd, &controls);
        // With the only worker occupied, the run cannot take a writer
        // between releasing our lock and acquiring a reader.
        build.wait_entered("other");
        drop(guard);
        let reader = UnitReader::lock(&lock);
        controls.resume("other");
        build.wait_for_stderr("waiting for file lock on build directory");
        let log = build.stderr();
        assert!(
            log.lines()
                .filter(|line| line.contains("probing unit lock access=Write")
                    && log_contains(line, lock.to_str().unwrap()))
                .count()
                > 1,
            "{log}"
        );
        assert_eq!(
            log.matches("reading previous build script output").count(),
            1,
            "{log}"
        );
        drop(reader);
        drop(directory);
        build.wait_success();
        assert!(controls.compiled("foo"));
    }
}

#[cargo_test]
fn skipped_dependency_releases_speculative_reader() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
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
        .file("src/lib.rs", "")
        .file("build.rs", "fn main() {}")
        .file("bar/Cargo.toml", &basic_manifest("bar", "1.0.0"))
        .file("bar/src/lib.rs", "")
        .build();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "check --compile-time-deps -Zunstable-options -Zfine-grain-locking",
    );
    cmd.env("WRAPPER_PAUSE", "build_script_build");
    let mut child = CargoProcess::spawn(cmd, &controls);
    child.wait_entered("build_script_build");
    let path = p.glob("target/debug/build/bar/*/.lock").next().unwrap();
    let peer = lock_writer(path.unwrap().parent().unwrap());
    controls.resume("build_script_build");
    child.wait_success();
    drop(peer);
    assert!(!controls.compiled("bar"));
}

/// A single blocked writer with no local writers cannot form a cycle.
/// Continue probing even after the queue's conflict grace period.
#[cargo_test]
fn slow_writer_keeps_shared_directory_access() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    let p = warning_project();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(&p, &wrapper, controls, CHECK);
        cmd.env("VARIANT", variant);
        cmd
    };
    check(&WrapperControls::new(), "old").run();
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let writer = lock_writer(&foo.unit_dir);
    let controls = WrapperControls::new();
    let mut child = CargoProcess::spawn(check(&controls, "new"), &controls);
    child.wait_for_stderr("waiting for unit lock");
    // Exceed the queue's one-second CONFLICT_GRACE with room for polling.
    let waiting = Instant::now();
    child.wait_until("a wait longer than the conflict grace period", || {
        waiting.elapsed() > Duration::from_millis(1500)
    });
    let log = child.stderr();
    assert_eq!(log.matches("waiting for unit lock").count(), 1, "{log}");
    assert!(!log.contains("Retrying"), "{log}");
    assert!(controls.invocations().is_empty());
    drop(writer);
    // A retry would block on the directory lock still held here.
    child.wait_success();
    drop(directory);
    assert_eq!(controls.invocations(), ["foo"]);
}

pub(super) fn lock_writer(dir: &Path) -> ProbeGuard {
    Probe::Exclusive.try_lock(&dir.join(".lock")).unwrap()
}

fn script_dir(p: &Project) -> PathBuf {
    let pattern = p
        .build_dir()
        .join("debug/build/foo/*/fingerprint/run-build-script-build-script-build");
    let marker = glob::glob(pattern.to_str().unwrap())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    marker.parent().unwrap().parent().unwrap().to_owned()
}

fn script_project() -> Project {
    project()
        .file(
            "Cargo.toml",
            r#"
            [workspace]
            members = ["other"]
            [package]
            name = "foo"
            version = "0.1.0"
            edition = "2021"
            links = "native"
            build = "build.rs"
        "#,
        )
        .file("src/lib.rs", r#"pub const VALUE: &str = env!("VALUE");"#)
        .file(
            "build.rs",
            r#"
            fn main() {
                let watch = std::env::var("WATCH").unwrap();
                println!("cargo:rerun-if-env-changed=WATCH");
                println!("cargo:rerun-if-env-changed={watch}");
                println!("cargo:rustc-env=VALUE={}", std::env::var(watch).unwrap_or_default());
            }
        "#,
        )
        .file("other/Cargo.toml", &basic_manifest("other", "0.1.0"))
        .file("other/src/lib.rs", "")
        .build()
}

fn while_writing(
    p: &Project,
    dir: &Path,
    controls: &WrapperControls,
    mut cmd: Execs,
    publish: impl FnOnce(&str),
) -> String {
    let other = UnitFiles::find(&p.build_dir(), "other");
    fs::remove_file(other.fingerprint_hash()).unwrap();
    let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let writer = lock_writer(dir);
    // Keep a worker active across the handoff. A slow test process must
    // not turn the wait into an idle conflict and trigger recovery.
    cmd.arg("-j2").env("WRAPPER_PAUSE", "other").env(
        "CARGO_LOG",
        "cargo::compiler::custom_build=debug,cargo::compiler::fingerprint=debug",
    );
    let mut child = CargoProcess::spawn(cmd, controls);
    child.wait_for_stderr("waiting for unit lock");
    child.wait_entered("other");
    let log = child.stderr();
    assert!(!log.contains("Retrying"), "{log}");
    assert!(
        !log.contains("reading previous build script output"),
        "{log}"
    );
    assert!(!log.contains("old local fingerprints deps"), "{log}");
    assert!(
        log.lines().any(|line| line.contains("fingerprint at:")
            && log_contains(line, other.unit_dir.to_str().unwrap())),
        "{log}"
    );
    assert!(
        !log.lines()
            .any(|line| line.contains("fingerprint at:")
                && log_contains(line, dir.to_str().unwrap())),
        "{log}"
    );
    let key = dir.file_name().unwrap().to_str().unwrap();
    assert!(
        !log.lines()
            .any(|line| line.contains("mtime-on-use forcing") && line.contains(key)),
        "{log}"
    );
    publish(&log);
    drop(writer);
    drop(directory);
    controls.resume("other");
    let exit = child.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert!(!exit.stderr.contains("Retrying"), "{}", exit.stderr);
    exit.stderr
}
