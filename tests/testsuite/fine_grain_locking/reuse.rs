//! Publication ordering between builds of the same units.

use super::*;

/// A follower that accepts a peer's publication needs only a read lock.
/// Another reader can use it before the follower's dependent finishes.
#[cargo_test]
fn accepted_peer_keeps_a_shared_guard() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    p.change_file(
        "Cargo.toml",
        &format!(
            "{}\n[workspace]\nmembers = ['d']\n",
            p.read_file("Cargo.toml")
        ),
    );
    let wrapper = recording_wrapper();
    let spawn = |name: &str, pause: &str| {
        let controls = WrapperControls::new();
        let mut cmd = cargo(&p, &wrapper, &controls, "check -v -j1 -Zfine-grain-locking");
        cmd.arg("-p")
            .arg(name)
            .env("VARIANT", "value")
            .env("WRAPPER_PAUSE", pause);
        if name == "p" {
            cmd.arg("-Zbuild-analysis")
                .env("CARGO_BUILD_ANALYSIS_ENABLED", "true")
                .masquerade_as_nightly_cargo(&["fine-grain-locking", "build-analysis"]);
        }
        CargoProcess::spawn(cmd, &controls)
    };
    let mut producer = spawn("d", "d");
    producer.wait_entered("d");
    let mut follower = spawn("p", "p");
    follower.wait_for_stderr("waiting for unit lock");
    producer.controls.resume("d");
    producer.wait_success();
    follower.wait_entered("p");
    assert_eq!(follower.controls.invocations(), ["p"]);
    let d = UnitFiles::find(&p.build_dir(), "d");
    assert!(Probe::Shared.try_lock(&d.lock()).is_some());
    assert!(Probe::Exclusive.try_lock(&d.lock()).is_none());

    let reader = spawn("d", "");
    let controls = reader.controls.clone();
    reader.wait_success();
    assert!(controls.invocations().is_empty());
    follower.controls.resume("p");
    follower.wait_success();
    assert_fingerprint_log(serde_json::json!({"d":"fresh", "p":"dirty"}));
}

/// An uncontended job with a known stale fingerprint need not repeat the
/// planning probe before requesting write access.
#[cargo_test]
fn known_stale_unit_probes_once_per_access() {
    if !locking_supported() {
        return;
    }
    let p = warning_project();
    let wrapper = recording_wrapper();
    let check = |variant: &str| {
        let controls = WrapperControls::new();
        let mut cmd = cargo(&p, &wrapper, &controls, "check -Zfine-grain-locking");
        cmd.env("VARIANT", variant)
            .env("CARGO_LOG", "cargo::util::flock=trace");
        let exit = CargoProcess::spawn(cmd, &controls).wait();
        assert!(exit.status.success(), "{}", exit.stderr);
        assert_eq!(controls.invocations(), ["foo"]);
        exit.stderr
    };
    check("old");
    let log = check("new");
    assert_eq!(
        log.matches("probing unit lock access=Read").count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.matches("probing unit lock access=Write").count(),
        1,
        "{log}"
    );
}

/// A new binary and its library share a lock. The library's dependent
/// can still validate its documentation after the binary finishes.
#[cargo_test]
fn active_doc_sibling_preserves_dependent_reuse() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers = ['a', 'b']\nresolver = '2'",
        )
        .file("a/Cargo.toml", &basic_manifest("a", "0.1.0"))
        .file("a/src/lib.rs", "pub struct Item;")
        .file("a/src/bin/tool.rs", "fn main() {}")
        .file(
            "b/Cargo.toml",
            &(basic_manifest("b", "0.1.0") + "\n[dependencies]\na = { path = '../a' }"),
        )
        .file("b/src/lib.rs", "extern crate a; pub use a::Item;")
        .build();
    let doc = |controls: &WrapperControls| {
        let mut cmd = cargo_doc(
            &p,
            controls,
            "doc --workspace --lib -j2 -Zfine-grain-locking",
        );
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"]);
        cmd
    };
    doc(&WrapperControls::new()).run();
    let controls = WrapperControls::new();
    doc(&controls).arg("--bins").run();
    assert_eq!(controls.invocations(), ["tool"]);
}

/// Documenting a new binary must not rebuild the already documented ones.
/// All three doc units share a lock, and each binary depends on the library.
#[cargo_test]
fn new_doc_target_preserves_its_fresh_siblings() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            &format!(
                "{}\ninclude = ['src/**', 'Cargo.toml']",
                basic_manifest("foo", "1.0.0")
            ),
        )
        .file("src/lib.rs", "//! LibraryDocs")
        .file("src/bin/first.rs", "//! FirstDocs\nfn main() {}")
        .file("src/bin/second.rs", "//! SecondDocs\nfn main() {}")
        .build();
    let doc = |targets: &str| {
        let controls = WrapperControls::new();
        let mut cmd = cargo_doc(
            &p,
            &controls,
            &format!("doc --no-deps --lib {targets} -Zfine-grain-locking"),
        );
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"])
            .env("CARGO_LOG", "cargo::compiler=debug");
        let CargoExit { status, stderr } = CargoProcess::spawn(cmd, &controls).wait();
        assert!(status.success(), "{stderr}");
        let invocations = controls.invocations();
        // The library and the first binary can be replayed even when
        // documenting the second binary requires their shared lock.
        assert_eq!(
            stderr.matches("preparing rustdoc command").count(),
            invocations.len(),
            "{stderr}"
        );
        invocations
    };
    doc("--bin first");
    assert_eq!(doc("--bins"), ["second"]);
    assert!(doc("--bins").is_empty());
    for (name, text) in [
        ("foo", "LibraryDocs"),
        ("first", "FirstDocs"),
        ("second", "SecondDocs"),
    ] {
        assert!(
            p.read_file(&format!("target/doc/{name}/index.html"))
                .contains(text)
        );
    }
}

/// A peer can publish a valid fingerprint without updating our HTML.
#[cargo_test]
fn documentation_is_local_to_the_target_directory() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "sample"
            version = "0.1.0"
            edition = "2021"
            include = ["src/**", "Cargo.toml"]
        "#,
        )
        .file("src/lib.rs", "//! BeforeChange")
        .build();
    let doc = |controls: &WrapperControls, target: &str| {
        let mut cmd = cargo_doc(&p, controls, "doc --no-deps -v -Zfine-grain-locking");
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking"])
            .env("CARGO_BUILD_BUILD_DIR", p.root().join("shared"))
            .env("CARGO_TARGET_DIR", p.root().join(target));
        cmd
    };
    let html = |target: &str| p.read_file(&format!("{target}/doc/sample/index.html"));
    doc(&WrapperControls::new(), "first").run();
    assert!(html("first").contains("BeforeChange"));
    p.root().move_into_the_past();
    p.change_file("src/lib.rs", "//! AfterChange");

    let producer = WrapperControls::new();
    let mut cmd = doc(&producer, "second");
    cmd.env("WRAPPER_PAUSE", "sample");
    let mut peer = CargoProcess::spawn(cmd, &producer);
    peer.wait_entered("sample");
    let follower = WrapperControls::new();
    let mut build = CargoProcess::spawn(doc(&follower, "first"), &follower);
    build.wait_for_stderr("waiting for unit lock");
    producer.resume("sample");
    peer.wait_success();
    build.wait_success();
    assert!(html("second").contains("AfterChange"));
    assert!(html("first").contains("AfterChange"));
}

#[cargo_test]
fn first_eligible_follower_replays_both_jobs() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut command = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        command.env("VARIANT", "new");
        command
    };
    check(&WrapperControls::new()).env("VARIANT", "old").run();
    let input = UnitFiles::find(&p.build_dir(), "d");
    let parent = UnitFiles::find(&p.build_dir(), "p");
    let old_hash = fs::read(parent.fingerprint_hash()).unwrap();
    let spawn = |pause: &str| {
        let controls = WrapperControls::new();
        let mut command = check(&controls);
        command
            .env("WRAPPER_PAUSE", pause)
            .arg("-Zmtime-on-use")
            .env("CARGO_LOG", "cargo::compiler::fingerprint=debug");
        CargoProcess::spawn(command, &controls)
    };
    // Make the follower see the input writer and the old parent.
    // Either build may acquire the parent first after the input is ready.
    let mut a = spawn("d,p");
    a.wait_entered("d");
    let mut b = spawn("p");
    b.wait_for_stderr("waiting for unit lock");
    a.controls.resume("d");
    let ca = a.controls.clone();
    a.wait_until("one process to start the parent", || {
        b.assert_running();
        ca.entered("p") || b.controls.entered("p")
    });
    let [producer, follower] = if ca.entered("p") { [a, b] } else { [b, a] };
    let started = |unit: &UnitFiles| fs::metadata(unit.timestamp()).unwrap().modified().unwrap();
    if started(&parent) <= started(&input) {
        // Ensure the strict-order premise on coarse filesystems.
        fs::set_times(
            parent.timestamp(),
            fs::FileTimes::new().set_modified(started(&input) + Duration::from_secs(2)),
        )
        .unwrap();
    }
    let produced = producer.controls.clone();
    produced.resume("p");
    let first = producer.wait();
    assert!(first.status.success(), "{}", first.stderr);
    assert!(!first.stderr.contains("Retrying"), "{}", first.stderr);
    assert_eq!(fs::read(parent.fingerprint_hash()).unwrap(), old_hash);
    let recorded = follower.controls.clone();
    recorded.resume("p");
    let result = follower.wait();
    assert!(result.status.success(), "{}", result.stderr);
    // Each command must run exactly once across the two processes.
    let mut commands = produced.invocations();
    commands.extend(recorded.invocations());
    commands.sort();
    assert_eq!(commands, ["d", "p"], "{}\n{}", first.stderr, result.stderr);
    assert!(!result.stderr.contains("Retrying"), "{}", result.stderr);
    // Both replays touch the fingerprint. Rejected comparisons,
    // including the two planning checks, must never touch either marker.
    let log = format!("{}\n{}", first.stderr, result.stderr);
    assert_eq!(log.matches("mtime-on-use forcing").count(), 2, "{log}");
    for stderr in [first.stderr, result.stderr] {
        assert!(stderr.contains("unused variable"), "{stderr}");
    }
}

/// The producer has already built the dependency and started its parent.
/// If both are unreadable during planning, the follower cannot establish
/// whether the parent accounts for the observed dependency.
#[cargo_test]
fn follower_arriving_during_parent_compilation() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut cmd = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        cmd.env("VARIANT", "new");
        cmd
    };
    check(&WrapperControls::new()).env("VARIANT", "old").run();
    let input = UnitFiles::find(&p.build_dir(), "d");

    let producer = WrapperControls::new();
    let mut command = check(&producer);
    command.env("WRAPPER_PAUSE", "p");
    let mut first = CargoProcess::spawn(command, &producer);
    first.wait_entered("p");
    let readable = Probe::Shared.try_lock(&input.lock()).is_some();

    let follower = WrapperControls::new();
    let mut second = CargoProcess::spawn(check(&follower), &follower);
    second.wait_for_stderr("waiting for unit lock");
    producer.resume("p");
    first.wait_success();
    let exit = second.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert!(!exit.stderr.contains("Retrying"), "{}", exit.stderr);
    assert_eq!(producer.invocations(), ["d", "p"]);
    if readable {
        assert!(follower.invocations().is_empty(), "{}", exit.stderr);
    } else {
        assert_eq!(follower.invocations(), ["p"], "{}", exit.stderr);
    }
}

#[cargo_test]
fn unchanged_parent_cannot_hide_a_new_local_input() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut command = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        command.env("VARIANT", "new");
        command
    };
    check(&WrapperControls::new()).env("VARIANT", "old").run();
    let parent = UnitFiles::find(&p.build_dir(), "p");
    let controls = WrapperControls::new();
    let mut command = check(&controls);
    command.env("WRAPPER_PAUSE", "d");
    let mut build = CargoProcess::spawn(command, &controls);
    build.wait_entered("d");
    // Another process can finish the parent after planning but before d's
    // new result is available. Even a future timestamp cannot rescue it.
    let peer = planning::lock_writer(&parent.unit_dir);
    File::options()
        .write(true)
        .open(parent.timestamp())
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(120))
        .unwrap();
    drop(peer);
    controls.resume("d");
    build.wait_success();
    assert_eq!(controls.invocations(), ["d", "p"]);
}

#[cargo_test]
fn busy_parent_requires_access_to_a_local_input() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    // Keep the queue active while the test holds the parent writer.
    // A slow handoff must not trigger idle conflict recovery.
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace]\nmembers=['other']\n"),
    );
    p.change_file("other/Cargo.toml", &basic_manifest("other", "1.0.0"));
    p.change_file("other/src/lib.rs", WARNING_LIB);
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut command = cargo(
            &p,
            &wrapper,
            controls,
            "check --workspace -v -j2 -Zfine-grain-locking",
        );
        command.env("VARIANT", "new");
        command
    };
    check(&WrapperControls::new()).env("VARIANT", "old").run();
    let input = UnitFiles::find(&p.build_dir(), "d");
    let parent = UnitFiles::find(&p.build_dir(), "p");
    let controls = WrapperControls::new();
    let mut command = check(&controls);
    command.env("WRAPPER_PAUSE", "d,other");
    let mut build = CargoProcess::spawn(command, &controls);
    build.wait_entered("d");
    build.wait_entered("other");
    // The peer excludes readers while d completes. A later timestamp
    // cannot prove that a peer read an input we still hold exclusively.
    let peer = planning::lock_writer(&parent.unit_dir);
    controls.resume("d");
    build.wait_for_stderr("waiting for unit lock");
    input.assert_published();
    let shared = Probe::Shared.try_lock(&input.lock()).is_some();
    let start = fs::metadata(input.timestamp()).unwrap().modified().unwrap();
    fs::set_times(
        parent.timestamp(),
        fs::FileTimes::new().set_modified(start + Duration::from_secs(2)),
    )
    .unwrap();
    drop(peer);
    controls.resume("other");
    let exit = build.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert!(!exit.stderr.contains("Retrying"), "{}", exit.stderr);
    let mut commands = controls.invocations();
    commands.sort();
    if shared {
        assert_eq!(commands, ["d", "other"]);
    } else {
        assert_eq!(commands, ["d", "other", "p"]);
    }
}

#[cargo_test(nightly, reason = "rustdoc JSON output is unstable")]
fn replay_creates_missing_doc_directories() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            &(basic_manifest("sample", "0.1.0") + "\ninclude = ['src/**', 'Cargo.toml']"),
        )
        .file("src/lib.rs", "pub struct Item;")
        .build();
    let json_doc = |controls: &WrapperControls, target: &str| {
        let mut cmd = cargo_doc(
            &p,
            controls,
            "doc --no-deps -v --output-format json -Zunstable-options",
        );
        cmd.masquerade_as_nightly_cargo(&["fine-grain-locking", "rustdoc-output-format"])
            .env("CARGO_BUILD_BUILD_DIR", p.root().join("shared"))
            .env("CARGO_TARGET_DIR", p.root().join(target));
        cmd
    };
    let doc = |controls: &WrapperControls, target: &str| {
        let mut cmd = json_doc(controls, target);
        cmd.arg("-Zfine-grain-locking");
        cmd
    };
    let producer = WrapperControls::new();
    let mut cmd = doc(&producer, "first");
    cmd.env("WRAPPER_PAUSE", "sample");
    let mut writer = CargoProcess::spawn(cmd, &producer);
    writer.wait_entered("sample");
    let follower = WrapperControls::new();
    let mut reader = CargoProcess::spawn(doc(&follower, "second"), &follower);
    reader.wait_for_stderr("waiting for unit lock");
    producer.resume("sample");
    writer.wait_success();
    reader.wait_success();

    // Cover both a hit after contention and a hit during planning.
    let fresh = WrapperControls::new();
    doc(&fresh, "third").run();
    let ordinary = WrapperControls::new();
    json_doc(&ordinary, "ordinary").run();
    let json = |target: &str| fs::read(p.root().join(target).join("doc/sample.json")).unwrap();
    let original = json("first");
    assert!(!original.is_empty());
    assert_eq!(producer.invocations(), ["sample"]);
    assert!(follower.invocations().is_empty());
    assert!(fresh.invocations().is_empty());
    assert!(ordinary.invocations().is_empty());
    assert_eq!(json("second"), original);
    assert_eq!(json("third"), original);
    assert_eq!(json("ordinary"), original);
}

#[cargo_test]
fn reused_busy_unit_is_recorded_in_build_manifest() {
    if !locking_supported() {
        return;
    }
    let p = registry_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut command = cargo(
            &p,
            &wrapper,
            controls,
            "check -j1 -Zfine-grain-locking -Zshared-object-storage",
        );
        command.env("VARIANT", "same");
        command
    };
    check(&WrapperControls::new()).run();
    let bar = UnitFiles::find(&p.build_dir(), "bar");
    let hash = reference_to_existing_object(&bar);
    let replay = || {
        clear_build_index();
        let peer = planning::lock_writer(&bar.unit_dir);
        let controls = WrapperControls::new();
        let mut build = CargoProcess::spawn(check(&controls), &controls);
        build.wait_for_stderr("waiting for unit lock");
        drop(peer);
        build.wait_success();
        assert!(!controls.compiled("bar"), "{:?}", controls.invocations());
        build_manifests()
    };
    assert_eq!(replay(), [[hash.clone()]]);
    fs::remove_file(storage_object(&hash)).unwrap();
    assert_eq!(replay(), [Vec::<String>::new()]);
    assert!(!exists(&storage_object(&hash)));
}

#[cargo_test]
fn cached_warning_still_fails_after_a_wait() {
    if !locking_supported() {
        return;
    }
    let p = warning_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut command = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        command.env("VARIANT", "same");
        command
    };
    check(&WrapperControls::new()).run();
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    let peer = planning::lock_writer(&foo.unit_dir);
    let controls = WrapperControls::new();
    let mut command = check(&controls);
    command.env("CARGO_BUILD_WARNINGS", "deny");
    let mut build = CargoProcess::spawn(command, &controls);
    build.wait_for_stderr("waiting for unit lock");
    drop(peer);
    let result = build.wait();
    assert_eq!(result.status.code(), Some(101), "{}", result.stderr);
    assert!(controls.invocations().is_empty(), "{}", result.stderr);
    assert!(
        result.stderr.contains("warnings are denied"),
        "{}",
        result.stderr
    );
    assert_eq!(
        result.stderr.matches("unused variable").count(),
        1,
        "{}",
        result.stderr
    );
}

#[cargo_test]
fn failed_peer_replay_releases_its_reader() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['foo','slow']\nresolver='2'",
        )
        .file("foo/Cargo.toml", &basic_manifest("foo", "1.0.0"))
        .file("foo/src/lib.rs", WARNING_LIB)
        .file("slow/Cargo.toml", &basic_manifest("slow", "1.0.0"))
        .file(
            "slow/src/lib.rs",
            r#"pub const INPUT: &str = env!("INPUT");"#,
        )
        .build();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "check -v --workspace -j2 -Zfine-grain-locking",
        );
        cmd.env("VARIANT", "same").env("INPUT", "new");
        cmd
    };
    check(&WrapperControls::new()).env("INPUT", "old").run();
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    let writer = planning::lock_writer(&foo.unit_dir);
    let cache = foo.message_cache();
    let saved = fs::read(&cache).unwrap();
    let controls = WrapperControls::new();
    let mut cmd = check(&controls);
    cmd.env("WRAPPER_PAUSE", "slow");
    let mut build = CargoProcess::spawn(cmd, &controls);
    build.wait_entered("slow");
    build.wait_for_stderr("waiting for unit lock");
    fs::write(&cache, [0xff]).unwrap();
    drop(writer);
    build.wait_for_stderr("UTF-8");
    // Check before Cargo exits, while an unrelated command is still running.
    let writer = planning::lock_writer(&foo.unit_dir);
    foo.assert_published();
    fs::write(cache, saved).unwrap();
    drop(writer);
    controls.resume("slow");
    let exit = build.wait();
    assert_eq!(exit.status.code(), Some(101), "{}", exit.stderr);
    assert_eq!(controls.invocations(), ["slow"]);

    let controls = WrapperControls::new();
    check(&controls)
        .with_stderr_contains("[WARNING] unused variable: [..]")
        .run();
    assert!(controls.invocations().is_empty());
}

#[cargo_test]
fn peer_hit_touches_marker_once() {
    if !locking_supported() {
        return;
    }
    let p = warning_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut command = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        command
            .env("VARIANT", variant)
            .env("CARGO_LOG", "cargo::compiler::fingerprint=debug");
        command
    };
    check(&WrapperControls::new(), "old").run();
    let foo = UnitFiles::find(&p.build_dir(), "foo");
    for (variant, flags, touches) in [
        ("old", &["-Zmtime-on-use"][..], 1),
        ("old", &[][..], 0),
        ("new", &["-Zmtime-on-use"][..], 0),
    ] {
        // A writer prevents a planning read. Only a successful replay
        // after it releases the lock may touch the fingerprint.
        let peer = planning::lock_writer(&foo.unit_dir);
        let controls = WrapperControls::new();
        let mut command = check(&controls, variant);
        command.args(flags);
        let mut build = CargoProcess::spawn(command, &controls);
        build.wait_for_stderr("waiting for unit lock");
        drop(peer);
        let CargoExit { status, stderr } = build.wait();
        assert!(status.success(), "{stderr}");
        assert_eq!(controls.compiled("foo"), variant == "new", "{stderr}");
        assert_eq!(
            stderr.matches("mtime-on-use forcing").count(),
            touches,
            "{stderr}"
        );
    }
}

#[cargo_test]
fn future_parent_cannot_hide_a_peer_replacement() {
    if !locking_supported() {
        return;
    }
    check_future_parent(Planning::Observed);
}

#[cargo_test]
fn future_parent_cannot_hide_a_busy_input() {
    if !locking_supported() {
        return;
    }
    check_future_parent(Planning::Busy);
}

enum Planning {
    Observed,
    Busy,
}

fn check_future_parent(planning: Planning) {
    let p = parent_and_dependency_project(DependencyKind::Path);
    // Two dependents give `other` priority over `d` without making
    // `other` another input that could independently dirty `p`.
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace]\nmembers = ['d', 'left', 'right']\n"),
    );
    p.change_file("other/Cargo.toml", &basic_manifest("other", "0.1.0"));
    p.change_file("other/src/lib.rs", "");
    for name in ["left", "right"] {
        p.change_file(
            &format!("{name}/Cargo.toml"),
            &(basic_manifest(name, "0.1.0") + "\n[dependencies]\nother = { path = '../other' }"),
        );
        p.change_file(&format!("{name}/src/lib.rs"), "");
    }
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut command = cargo(&p, &wrapper, controls, "check -v -j1 -Zfine-grain-locking");
        command.env("VARIANT", "same");
        command
    };
    check(&WrapperControls::new()).run();
    let input = UnitFiles::find(&p.build_dir(), "d");
    let parent = UnitFiles::find(&p.build_dir(), "p");
    p.root().move_into_the_past();
    p.build_dir().move_into_the_past();

    let future = std::time::SystemTime::now() + Duration::from_secs(120);
    fs::set_times(
        parent.timestamp(),
        fs::FileTimes::new().set_modified(future),
    )
    .unwrap();
    p.change_file("d/src/lib.rs", "pub fn f() -> bool { true }");

    let controls = WrapperControls::new();
    let peer = WrapperControls::new();
    let mut producer = check(&peer);
    producer.arg("-p").arg("d");
    let build = match planning {
        Planning::Observed => {
            // The follower observed both d and p. Keep its only worker
            // occupied until another Cargo publishes d.
            let mut cmd = check(&controls);
            cmd.arg("--workspace")
                .env("WRAPPER_PAUSE", "other")
                .env("CARGO_LOG", "cargo::util::flock=trace");
            let mut build = CargoProcess::spawn(cmd, &controls);
            build.wait_entered("other");
            producer.run();
            // A fresh-use touch cannot justify replay of the old p.
            fs::set_times(
                parent.fingerprint_hash(),
                fs::FileTimes::new().set_modified(future),
            )
            .unwrap();
            controls.resume("other");
            build
        }
        Planning::Busy => {
            // The follower sees only p. Its first protected observation
            // of d will be valid but cannot prove p incorporated it.
            producer.env("WRAPPER_PAUSE", "d");
            let mut other = CargoProcess::spawn(producer, &peer);
            other.wait_entered("d");
            let mut build = CargoProcess::spawn(check(&controls), &controls);
            build.wait_for_stderr("waiting for unit lock");
            peer.resume("d");
            other.wait_success();
            build
        }
    };
    assert_eq!(peer.invocations(), ["d"]);
    let CargoExit { status, stderr } = build.wait();
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(stderr.contains("E0308"), "{stderr}");
    assert!(!stderr.contains("Retrying"), "{stderr}");
    assert!(controls.compiled("p"));
    assert!(!controls.compiled("d"));
    if matches!(planning, Planning::Observed) {
        // Planning found a stale d, so the first admission takes a
        // writer. Accept the replacement under that guard before mutation.
        let path = input.lock();
        let path = path.to_str().unwrap();
        let probes = |access: &str| {
            stderr
                .lines()
                .filter(|line| line.contains(access) && log_contains(line, path))
                .count()
        };
        assert_eq!(probes("probing unit lock access=Read"), 1, "{stderr}");
        assert_eq!(probes("probing unit lock access=Write"), 1, "{stderr}");
    }
}
