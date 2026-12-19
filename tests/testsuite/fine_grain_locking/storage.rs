//! Storage references during unit rebuilds and fresh replay.

use super::*;

/// Why a build does not use shared storage.
#[derive(Clone, Copy, Debug)]
enum WithoutStorage {
    /// `-Zshared-object-storage` is not passed.
    NotRequested,
    /// Shared storage cannot be initialized.
    Unavailable,
}

/// How a test damages a fresh unit's reference to shared storage.
#[derive(Clone, Copy, Debug)]
enum DamagedReference {
    Missing,
    /// The reference is valid, but its object was garbage collected.
    Collected,
    Malformed,
}

fn bar_rmeta(p: &Project) -> Vec<u8> {
    let rmeta = p
        .glob("target/debug/build/bar/*/out/libbar-*.rmeta")
        .next()
        .unwrap()
        .unwrap();
    fs::read(rmeta).unwrap()
}

#[cargo_test]
fn dirty_hash_write_failure_rebuilds() {
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = registry_project();
        let check = |controls: &WrapperControls| {
            let mut execs = cargo(&p, &wrapper, controls, "check -Zshared-object-storage");
            execs.args(locking.args()).env("VARIANT", "new");
            execs
        };

        check(&WrapperControls::new()).env("VARIANT", "old").run();
        let bar = UnitFiles::find(&p.build_dir(), "bar");
        let old_hash = reference_to_existing_object(&bar);

        // The reference cannot be written once the old one is removed.
        clear_build_index();
        let controls = WrapperControls::new();
        let mut build = {
            let mut execs = check(&controls);
            execs.env("WRAPPER_PAUSE", "bar");
            CargoProcess::spawn(execs, &controls)
        };
        build.wait_entered("bar");
        bar.assert_invalid();
        assert!(!exists(&bar.output_hash()), "{locking:?}");
        fs::create_dir(bar.output_hash()).unwrap();
        controls.resume("bar");
        let CargoExit { status, stderr } = build.wait();
        assert!(!status.success(), "{locking:?}");
        assert!(
            stderr.contains("failed to write `") && stderr.contains("output-hash`"),
            "{stderr}"
        );
        bar.assert_invalid();
        assert!(build_manifests().is_empty(), "{locking:?}");

        fs::remove_dir(bar.output_hash()).unwrap();
        let controls = WrapperControls::new();
        check(&controls).run();
        assert!(controls.compiled("bar"), "{locking:?}");
        bar.assert_published();
        let hash = reference_to_existing_object(&bar);
        assert_ne!(hash, old_hash, "{locking:?}");
        assert_eq!(build_manifests(), [[hash]], "{locking:?}");

        let controls = WrapperControls::new();
        check(&controls).run();
        assert!(controls.invocations().is_empty(), "{locking:?}");
    }
}

#[cargo_test]
fn failed_storage_repair_keeps_fresh_unit() {
    if !locking_supported() {
        return;
    }
    let p = registry_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls| {
        let mut execs = cargo(&p, &wrapper, controls, "check -Zshared-object-storage");
        execs.env("VARIANT", "old");
        execs
    };

    check(&WrapperControls::new()).run();
    let bar = UnitFiles::find(&p.build_dir(), "bar");
    fs::remove_file(bar.output_hash()).unwrap();
    let missing = bar.snapshot();

    {
        let _readonly = paths::ReadOnly::new(bar.fingerprint_dir());
        // Some platforms and users can still create files in a read-only
        // directory.
        let probe = bar.fingerprint_dir().join("probe");
        match File::create(&probe) {
            Ok(file) => {
                drop(file);
                fs::remove_file(&probe).unwrap();
                eprintln!("skipping: a read-only directory still allows creating files");
                return;
            }
            Err(err) => assert_eq!(err.kind(), ErrorKind::PermissionDenied),
        }
        let controls = WrapperControls::new();
        check(&controls)
            .with_status(101)
            .with_stderr_contains("[ERROR] failed to write `[..]/fingerprint/output-hash`")
            .run();
        assert!(controls.invocations().is_empty());
    }
    assert_eq!(bar.snapshot(), missing);

    let controls = WrapperControls::new();
    check(&controls).run();
    assert!(controls.invocations().is_empty());
    _ = reference_to_existing_object(&bar);
}

#[cargo_test]
fn fresh_storage_hit_does_not_repair_under_shared() {
    if !locking_supported() {
        return;
    }
    let p = registry_project();
    let wrapper = recording_wrapper();
    let check = |locking: Locking| {
        clear_build_index();
        let controls = WrapperControls::new();
        let mut execs = cargo(&p, &wrapper, &controls, "check -Zshared-object-storage");
        execs.args(locking.args()).env("VARIANT", "old");
        execs.run();
        assert!(controls.invocations().is_empty(), "{locking:?}");
        build_manifests()
    };

    cargo(
        &p,
        &wrapper,
        &WrapperControls::new(),
        "check -Zshared-object-storage",
    )
    .env("VARIANT", "old")
    .run();
    let bar = UnitFiles::find(&p.build_dir(), "bar");
    let hash = reference_to_existing_object(&bar);

    // A valid reference is registered.
    assert_eq!(check(Locking::PerUnit), [[hash.clone()]]);

    fs::write(bar.output_hash(), hash.to_uppercase()).unwrap();
    let uppercase = bar.snapshot();
    assert_eq!(check(Locking::PerUnit), [[hash.clone()]]);
    assert_eq!(bar.snapshot(), uppercase);

    let aggregate = storage_object(&hash);
    let bytes = fs::read(&aggregate).unwrap();
    let unit: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let member = unit["objects"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .as_str()
        .unwrap();
    let member_path = storage_object(member);
    // Remove the link before damaging a possibly hard-linked member.
    fs::remove_file(&member_path).unwrap();
    assert_eq!(check(Locking::PerUnit), [Vec::<String>::new()]);
    fs::write(&member_path, "corrupt").unwrap();
    for locking in [Locking::PerUnit, Locking::Directory] {
        assert_eq!(check(locking), [Vec::<String>::new()]);
        assert_eq!(fs::read(&member_path).unwrap(), b"corrupt");
    }
    fs::remove_file(&member_path).unwrap();
    assert_eq!(check(Locking::Directory), [[hash.clone()]]);

    fs::remove_file(&aggregate).unwrap();
    fs::create_dir(&aggregate).unwrap();
    let snapshot = bar.snapshot();
    for locking in [Locking::PerUnit, Locking::Directory] {
        assert_eq!(check(locking), [Vec::<String>::new()]);
        assert!(aggregate.is_dir());
        assert_eq!(bar.snapshot(), snapshot);
    }
    fs::remove_dir(&aggregate).unwrap();
    assert_eq!(check(Locking::Directory), [[hash.clone()]]);
    assert_eq!(fs::read(&aggregate).unwrap(), bytes);

    for damage in [
        DamagedReference::Missing,
        DamagedReference::Collected,
        DamagedReference::Malformed,
    ] {
        match damage {
            DamagedReference::Malformed => fs::write(bar.output_hash(), [0xff; 65]).unwrap(),
            DamagedReference::Missing => fs::remove_file(bar.output_hash()).unwrap(),
            DamagedReference::Collected => fs::remove_file(storage_object(&hash)).unwrap(),
        }
        let damaged = bar.snapshot();

        // A shared reader leaves the reference alone and registers nothing.
        assert_eq!(
            check(Locking::PerUnit),
            [Vec::<String>::new()],
            "{damage:?}"
        );
        assert_eq!(bar.snapshot(), damaged, "{damage:?}");

        // An exclusive build repairs the reference without recompiling.
        assert_eq!(check(Locking::Directory), [[hash.clone()]], "{damage:?}");
        assert_eq!(reference_to_existing_object(&bar), hash, "{damage:?}");
    }
}

#[cargo_test]
fn storage_toggle_forgets_old_hash() {
    let supported = locking_supported();
    let wrapper = recording_wrapper();
    for locking in [Locking::Directory, Locking::PerUnit] {
        for without_storage in [WithoutStorage::NotRequested, WithoutStorage::Unavailable] {
            let context = format!("{locking:?} {without_storage:?}");
            let p = registry_project();
            let check = |controls: &WrapperControls, variant: &str| {
                let mut execs = cargo(&p, &wrapper, controls, "check");
                execs.args(locking.args()).env("VARIANT", variant);
                execs
            };

            check(&WrapperControls::new(), "old")
                .arg("-Zshared-object-storage")
                .run();
            let bar = UnitFiles::find(&p.build_dir(), "bar");
            let old_hash = reference_to_existing_object(&bar);
            let old_rmeta = bar_rmeta(&p);

            // The reference to the old output goes away with the output.
            let controls = WrapperControls::new();
            let mut execs = check(&controls, "new");
            match without_storage {
                WithoutStorage::NotRequested => {}
                WithoutStorage::Unavailable => {
                    execs
                        .arg("-Zshared-object-storage")
                        .env("__CARGO_TEST_SHARED_STORAGE_DIFFERENT_FILESYSTEM", "1");
                }
            }
            execs.run();
            assert!(controls.compiled("bar"), "{context}");
            assert_ne!(bar_rmeta(&p), old_rmeta, "{context}");
            assert!(!exists(&bar.output_hash()), "{context}");
            assert!(exists(&storage_object(&old_hash)), "{context}");

            // The fresh unit is not registered with the old output.
            clear_build_index();
            let controls = WrapperControls::new();
            check(&controls, "new").arg("-Zshared-object-storage").run();
            assert!(controls.invocations().is_empty(), "{context}");
            match locking {
                // Only an acquired exclusive guard permits a repair.
                Locking::Directory if supported => {
                    let new_hash = reference_to_existing_object(&bar);
                    assert_ne!(new_hash, old_hash, "{context}");
                    assert_eq!(build_manifests(), [[new_hash]], "{context}");
                }
                Locking::Directory | Locking::PerUnit => {
                    assert!(!exists(&bar.output_hash()), "{context}");
                    assert_eq!(build_manifests(), [Vec::<String>::new()], "{context}");
                }
            }
        }
    }
}

#[cargo_test]
fn waiting_writer_preserves_storage_reference() {
    if !locking_supported() {
        return;
    }
    let p = registry_project();
    let wrapper = recording_wrapper();
    let check = |controls: &WrapperControls, variant: &str| {
        let mut execs = cargo(
            &p,
            &wrapper,
            controls,
            "check -j1 -Zfine-grain-locking -Zshared-object-storage",
        );
        execs.env("VARIANT", variant);
        execs
    };

    check(&WrapperControls::new(), "old").run();
    let bar = UnitFiles::find(&p.build_dir(), "bar");
    let warm = bar.snapshot();
    let warm_hash = reference_to_existing_object(&bar);

    let reader = ReadPeer::lock(&p.build_dir(), &bar);
    let controls = WrapperControls::new();
    let mut writer = {
        let mut execs = check(&controls, "new");
        execs.env("WRAPPER_PAUSE", "bar");
        CargoProcess::spawn(execs, &controls)
    };
    writer.wait_for_stderr("waiting for unit lock");
    writer.assert_running();
    assert_eq!(bar.snapshot(), warm);
    assert!(controls.invocations().is_empty());

    drop(reader);
    writer.wait_entered("bar");
    bar.assert_invalid();
    assert!(!exists(&bar.output_hash()));
    controls.resume("bar");
    writer.wait_success();
    bar.assert_published();
    assert_ne!(reference_to_existing_object(&bar), warm_hash);
}
