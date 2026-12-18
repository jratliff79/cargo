//! Build runner tests with separate host and target layouts.

use std::fs;

use super::*;
use crate::compiler::fingerprint::prepare_fresh_storage;
use crate::compiler::layout::BuildDirAccess;
use crate::compiler::{CompileTarget, UnitInterner};
use crate::ops::{CompileOptions, create_bcx};
use crate::util::flock::{SkippedLock, test_support};
use crate::workspace::Workspace;

#[test]
fn fresh_repair_checks_the_host_for_build_dependencies() {
    with_dependency(BuildDirUse::Exclusive, |runner, target_unit, _| {
        let host_unit = runner
            .bcx
            .unit_graph
            .keys()
            .find(|unit| unit.kind == CompileKind::Host && !unit.is_local() && unit.target.is_lib())
            .unwrap()
            .clone();
        assert_eq!(host_unit.pkg.package_id(), target_unit.pkg.package_id());
        assert!(prepare_fresh_storage(runner, &host_unit).unwrap().is_some());
        runner
            .files
            .as_mut()
            .unwrap()
            .host
            .skip_build_lock_for_test(SkippedLock::NfsRoot);
        assert!(prepare_fresh_storage(runner, &host_unit).unwrap().is_none());
        assert!(
            prepare_fresh_storage(runner, target_unit)
                .unwrap()
                .is_some()
        );
    });
}

#[test]
fn fresh_repair_requires_directory_exclusion() {
    for locking in [BuildDirUse::Exclusive, BuildDirUse::FineGrained] {
        with_dependency(locking, |runner, unit, target| {
            let reference = runner.files().output_hash_path(unit);
            let output = runner.files().out_dir(unit).join("libfoo.rlib");
            fs::write(&output, "artifact").unwrap();
            for skipped in lock_outcomes(runner) {
                let can_repair = skipped.is_none() && locking == BuildDirUse::Exclusive;
                // The host lock remains held and cannot authorize target repair.
                if locking == BuildDirUse::Exclusive {
                    assert!(matches!(
                        runner.files().host.build_dir().access(),
                        BuildDirAccess::Exclusive { .. }
                    ));
                }
                if let Some(skipped) = skipped {
                    skip_target_lock(runner, target, skipped);
                }
                for contents in [None, Some("0".repeat(64).as_str())] {
                    if let Some(contents) = contents {
                        fs::write(&reference, contents).unwrap();
                    }
                    let publisher = prepare_fresh_storage(runner, unit).unwrap();
                    assert_eq!(publisher.is_some(), can_repair);
                    assert!(runner.object_storage_outputs.is_empty());
                    assert_eq!(fs::read_to_string(&output).unwrap(), "artifact");
                    assert_eq!(fs::read_to_string(&reference).ok().as_deref(), contents);
                }
                fs::remove_file(&reference).unwrap();
            }
        });
    }
}

#[test]
fn fresh_registration_survives_skipped_directory() {
    for locking in [BuildDirUse::Exclusive, BuildDirUse::FineGrained] {
        with_dependency(locking, |runner, unit, target| {
            let reference = runner.files().output_hash_path(unit);
            let storage = runner.files().shared_storage().unwrap();
            let hash = storage
                .insert_or_dedup_out_dir(&runner.files().out_dir(unit))
                .unwrap();
            fs::write(&reference, &hash).unwrap();
            for skipped in lock_outcomes(runner) {
                if let Some(skipped) = skipped {
                    skip_target_lock(runner, target, skipped);
                }
                assert!(prepare_fresh_storage(runner, unit).unwrap().is_none());
                assert_eq!(
                    runner.object_storage_outputs,
                    BTreeSet::from([hash.clone()])
                );
                runner.object_storage_outputs.clear();
            }
            fs::remove_file(&reference).unwrap();
            fs::create_dir(&reference).unwrap();
            let err = prepare_fresh_storage(runner, unit).err().unwrap();
            assert_eq!(
                err.to_string(),
                format!("failed to read `{}`", reference.display())
            );
        });
    }
}

/// The acquired lock, followed by each reason Cargo may skip it.
fn lock_outcomes(runner: &BuildRunner<'_, '_>) -> [Option<SkippedLock>; 4] {
    let file = || fs::File::open(runner.bcx.ws.root().join("Cargo.toml")).unwrap();
    [
        None,
        Some(SkippedLock::NfsRoot),
        Some(SkippedLock::NfsFile { _file: file() }),
        Some(SkippedLock::UnsupportedOperation { _file: file() }),
    ]
}

fn skip_target_lock(runner: &mut BuildRunner<'_, '_>, target: CompileTarget, skipped: SkippedLock) {
    runner
        .files
        .as_mut()
        .unwrap()
        .target
        .get_mut(&target)
        .unwrap()
        .skip_build_lock_for_test(skipped);
}

fn with_dependency(
    locking: BuildDirUse,
    test: impl FnOnce(&mut BuildRunner<'_, '_>, &Unit, CompileTarget),
) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    if !test_support::locking_supported(root) {
        return;
    }
    for (file, contents) in [
        (
            "Cargo.toml",
            "[package]\nname='app'\nversion='1.0.0'\nedition='2021'\n[dependencies]\nfoo='1'\n[build-dependencies]\nfoo='1'",
        ),
        ("src/lib.rs", ""),
        ("build.rs", "fn main() {}"),
        (
            ".cargo/config.toml",
            "[source.crates-io]\nreplace-with='test'\n[source.test]\ndirectory='vendor'",
        ),
        (
            "vendor/foo/Cargo.toml",
            "[package]\nname='foo'\nversion='1.0.0'\nedition='2021'",
        ),
        ("vendor/foo/src/lib.rs", ""),
        (
            "vendor/foo/.cargo-checksum.json",
            r#"{"files":{},"package":null}"#,
        ),
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    let mut gctx = test_support::context(root);
    gctx.nightly_features_allowed = true;
    let mut flags = vec!["shared-object-storage".to_string()];
    if locking == BuildDirUse::FineGrained {
        flags.push("fine-grain-locking".to_string());
    }
    gctx.configure(
        0,
        true,
        None,
        false,
        false,
        true,
        &Some(root.join("target")),
        &flags,
        &[],
    )
    .unwrap();
    let ws = Workspace::new(&root.join("Cargo.toml"), &gctx).unwrap();
    assert!(ws.build_dir().as_path_unlocked().starts_with(root));
    assert!(ws.target_dir().as_path_unlocked().starts_with(root));
    let target = CompileTarget::new(env!("RUST_HOST_TARGET"), false).unwrap();
    let mut options = CompileOptions::new(&gctx, UserIntent::Build).unwrap();
    options.build_config.requested_kinds = vec![CompileKind::Target(target)];
    let interner = UnitInterner::new();
    let bcx = create_bcx(&ws, &options, &interner, None).unwrap();
    let mut runner = BuildRunner::new(&bcx).unwrap();
    let _cache_lock = gctx
        .acquire_package_cache_lock(CacheLockMode::Shared)
        .unwrap();
    runner.lto = crate::compiler::lto::generate(&bcx).unwrap();
    runner.prepare_units().unwrap();
    let unit = bcx
        .unit_graph
        .keys()
        .find(|unit| unit.kind == CompileKind::Target(target) && !unit.is_local())
        .unwrap();
    assert_eq!(unit.kind, CompileKind::Target(target));
    fs::create_dir_all(runner.files().fingerprint_dir(unit)).unwrap();
    let out = runner.files().out_dir(unit);
    fs::create_dir_all(&out).unwrap();
    test(&mut runner, unit, target);
}
