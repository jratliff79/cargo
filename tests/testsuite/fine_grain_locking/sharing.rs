//! A producer can finish while direct and transitive consumers overlap.

use super::*;

#[cargo_test]
fn completed_input_protects_overlapping_consumers() {
    if !locking_supported() {
        return;
    }
    let mut p = project().file(
        "Cargo.toml",
        "[workspace]\nmembers = ['base', 'left', 'right', 'top']\nresolver='2'",
    );
    for (name, input) in [
        ("base", None),
        ("left", Some("base")),
        ("right", Some("base")),
        ("top", Some("left")),
    ] {
        let mut manifest = basic_manifest(name, "1.0.0");
        let body = if let Some(dep) = input {
            manifest.push_str(&format!(
                "\n[dependencies]\n{dep} = {{ path = '../{dep}' }}\n"
            ));
            format!("pub fn call() {{ {dep}::call() }}")
        } else {
            "pub fn call() {}".to_owned()
        };
        p = p
            .file(&format!("{name}/Cargo.toml"), &manifest)
            .file(&format!("{name}/src/lib.rs"), &body);
    }
    let p = p.build();
    let wrapper = recording_wrapper();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &controls,
        "build --workspace -j4 -Zfine-grain-locking --target-dir leader",
    );
    let build_dir = p.root().join("build-dir");
    cmd.env("CARGO_BUILD_BUILD_DIR", &build_dir)
        .env("WRAPPER_PAUSE", "base,left,right,top")
        .env("WRAPPER_PAUSE_AFTER", "base")
        .env("CARGO_LOG", "cargo::compiler::locking=trace");
    let mut leader = CargoProcess::spawn(cmd, &controls);
    leader.wait_entered("base");
    leader.wait_entered("left");
    leader.wait_entered("right");

    let path = p
        .glob("build-dir/debug/build/base/*/.lock")
        .next()
        .unwrap()
        .unwrap();
    let reader = File::open(&path).unwrap();
    let writer = File::options().read(true).write(true).open(&path).unwrap();
    assert!(matches!(
        reader.try_lock_shared(),
        Err(TryLockError::WouldBlock)
    ));

    // Check that a writer is excluded before publication and while consumers
    // run. This cannot establish whether the kernel conversion is atomic.
    let (ready, started) = std::sync::mpsc::sync_channel(0);
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        assert!(matches!(writer.try_lock(), Err(TryLockError::WouldBlock)));
        ready.send(()).unwrap();
        writer.lock().unwrap();
        let _ = tx.send(());
    });
    started.recv_timeout(WAIT_TIMEOUT).unwrap();
    controls.resume("base");
    controls.resume("left");
    leader.wait_entered("top");
    let completion = format!("completed unit lock {}", path.display());
    leader.wait_for_stderr(&completion);
    let shared = leader
        .stderr()
        .lines()
        .any(|line| line.contains(&completion) && line.contains("access=Read"));
    let unit = UnitFiles::find(&build_dir, "base");
    unit.assert_published();
    assert_eq!(unit.lock(), path);
    assert!(rx.try_recv().is_err());

    // Unverified filesystems keep the writer. On a sharing backend a
    // second Cargo can finish using the input while both consumers run.
    match reader.try_lock_shared() {
        Ok(()) => {
            assert!(shared);
            reader.unlock().unwrap();
            let peer = WrapperControls::new();
            let mut cmd = cargo(
                &p,
                &wrapper,
                &peer,
                "build -p base -v -Zfine-grain-locking --target-dir peer",
            );
            cmd.env("CARGO_BUILD_BUILD_DIR", &build_dir);
            CargoProcess::spawn(cmd, &peer).wait_success();
            assert!(peer.invocations().is_empty());
        }
        Err(TryLockError::WouldBlock) => {
            eprintln!("unit lock downgrade unavailable here, testing retained writer");
            assert!(!shared);
        }
        Err(err) => panic!("unexpected lock failure: {err}"),
    }
    controls.resume("right");
    leader.assert_running();
    assert!(rx.try_recv().is_err());
    controls.resume("top");
    leader.wait_success();
    rx.recv_timeout(WAIT_TIMEOUT).unwrap();
    waiter.join().unwrap();
}

/// A changed input needs a writer. Once the producer shares its lock, the
/// wait can form a cycle with another reader and is subject to the grace period.
#[cargo_test]
fn incompatible_follower_observes_the_current_lock_mode() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    p.change_file(
        "Cargo.toml",
        &format!(
            "{}\n[workspace]\nmembers=['d']\n",
            p.read_file("Cargo.toml")
        ),
    );
    let wrapper = recording_wrapper();
    let producer = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &producer,
        "check -p p -j1 -Zfine-grain-locking",
    );
    cmd.env("VARIANT", "old").env("WRAPPER_PAUSE", "p");
    let mut first = CargoProcess::spawn(cmd, &producer);
    first.wait_entered("p");
    let input = UnitFiles::find(&p.build_dir(), "d");
    let shared = Probe::Shared.try_lock(&input.lock()).is_some();

    let follower = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &wrapper,
        &follower,
        "check -p d -v -Zfine-grain-locking",
    );
    cmd.env("VARIANT", "new");
    let mut second = CargoProcess::spawn(cmd, &follower);
    second.wait_for_stderr("waiting for unit lock");
    if shared {
        second.wait_for_stderr("waiting for file lock on build directory");
    }
    assert!(follower.invocations().is_empty());
    producer.resume("p");
    first.wait_success();
    let exit = second.wait();
    assert!(exit.status.success(), "{}", exit.stderr);
    assert_eq!(
        exit.stderr
            .matches("build with exclusive directory access")
            .count(),
        usize::from(shared),
        "{}",
        exit.stderr
    );
    assert_eq!(follower.invocations(), ["d"]);
}

/// A producer can lose its lock after it supplied early metadata. An
/// already running consumer must leave its fingerprint invalid in that case.
#[cfg(debug_assertions)]
#[cargo_test]
fn lost_protection_prevents_pipelined_publication() {
    if !locking_supported() {
        return;
    }
    let p = parent_and_dependency_project(DependencyKind::Path);
    let wrapper = recording_wrapper();
    let build = |controls: &WrapperControls, variant: &str| {
        let mut cmd = cargo(
            &p,
            &wrapper,
            controls,
            "build -j2 --keep-going -Zfine-grain-locking",
        );
        cmd.env("VARIANT", variant);
        cmd
    };
    build(&WrapperControls::new(), "old").run();
    let parent = UnitFiles::find(&p.build_dir(), "p");

    let controls = WrapperControls::new();
    let mut cmd = build(&controls, "new");
    cmd.arg("--message-format=json")
        .env("__CARGO_TEST_UNIT_LOCK_DOWNGRADE_CONFLICT", "1")
        .env("WRAPPER_PAUSE", "d,p")
        .env("WRAPPER_PAUSE_AFTER", "d");
    let mut leader = CargoProcess::spawn(cmd, &controls);
    leader.wait_entered("d");
    leader.wait_entered("p");
    controls.resume("d");
    leader.wait_for_stderr("lost exclusive access while sharing unit lock");
    assert!(Probe::Shared.try_lock(&parent.lock()).is_none());
    controls.resume("p");
    let CargoExit { status, stderr } = leader.wait();
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(
        stderr.contains("cannot publish outputs after losing a unit lock"),
        "{stderr}"
    );
    let json = fs::read_to_string(controls.path("stdout")).unwrap();
    let announced = |name: &str| {
        json.lines().any(|line| {
            let message: serde_json::Value = serde_json::from_str(line).unwrap();
            message["reason"] == "compiler-artifact" && message["target"]["name"] == name
        })
    };
    assert!(announced("d"), "{json}");
    assert!(!announced("p"), "{json}");
    parent.assert_invalid();

    let retry = WrapperControls::new();
    build(&retry, "new").run();
    assert_eq!(retry.invocations(), ["p"]);
    parent.assert_published();
}

/// Lost protection can affect any pending job, including independent roots.
#[cfg(debug_assertions)]
#[cargo_test]
fn lost_protection_stops_admission_even_with_keep_going() {
    if !locking_supported() {
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['a','d','other']\nresolver='2'",
        )
        .file(
            "a/Cargo.toml",
            &(basic_manifest("a", "1.0.0") + "\n[dependencies]\nd={path='../d'}"),
        )
        .file("a/src/lib.rs", "pub fn a() { d::call() }")
        .file("d/Cargo.toml", &basic_manifest("d", "1.0.0"))
        .file("d/src/lib.rs", "pub fn call() {}")
        .file("other/Cargo.toml", &basic_manifest("other", "1.0.0"))
        .file("other/src/lib.rs", "")
        .build();
    let controls = WrapperControls::new();
    let mut cmd = cargo(
        &p,
        &recording_wrapper(),
        &controls,
        "check --workspace --keep-going -j1 -v -Zfine-grain-locking",
    );
    cmd.env("__CARGO_TEST_UNIT_LOCK_DOWNGRADE_CONFLICT", "1");
    let CargoExit { status, stderr } = CargoProcess::spawn(cmd, &controls).wait();
    assert_eq!(status.code(), Some(101), "{stderr}");
    assert!(
        stderr.contains("lost exclusive access while sharing unit lock"),
        "{stderr}"
    );
    assert!(!stderr.contains("Retrying"), "{stderr}");
    // The dependency has higher priority than the independent root.
    assert_eq!(controls.invocations(), ["d"], "{stderr}");
}
