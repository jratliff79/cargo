//! Storage references during unit rebuilds and fresh replay.

use super::*;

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

    let reader = UnitReader::lock(&bar.lock());
    let controls = WrapperControls::new();
    let mut writer = {
        let mut execs = check(&controls, "new");
        execs.env("WRAPPER_PAUSE", "bar");
        CargoProcess::spawn(execs, &controls)
    };
    writer.wait_for_stderr("Checking bar");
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
