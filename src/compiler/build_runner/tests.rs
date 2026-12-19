//! Build runner tests with separate host and target layouts.

use std::fs;

use super::*;
use crate::compiler::fingerprint::prepare_fresh_storage;
use crate::compiler::{CompileTarget, UnitInterner};
use crate::ops::{CompileFilter, CompileOptions, FilterRule, LibRule, Packages, create_bcx};
use crate::util::flock::{SkippedLock, test_support};
use crate::workspace::Workspace;

#[test]
fn explicit_exclusive_ignores_fine_grain_flag() {
    with_dependency(
        BuildDirUse::FineGrained,
        UserIntent::Build,
        |runner, unit, _| {
            let bcx = runner.bcx;
            let lock = runner.files().build_unit_lock(unit);
            assert!(runner.locks.keys().is_some());
            let exclusive =
                BuildRunner::with_jobserver(bcx, BuildDirUse::Exclusive, runner.jobserver.clone())
                    .unwrap();
            drop(std::mem::replace(runner, exclusive));

            runner.lto = crate::compiler::lto::generate(bcx).unwrap();
            runner.prepare_units().unwrap();
            runner
                .require_exclusive(&RetryReason::DescriptorPressure)
                .unwrap();
            assert!(runner.locks.keys().is_none());
            use crate::util::flock::{UnitAccess, UnitProbe, probe_unit};
            assert!(matches!(
                probe_unit(&lock, UnitAccess::Write).unwrap(),
                UnitProbe::Acquired { .. }
            ));
        },
    );
}

#[test]
fn fresh_repair_checks_the_host_for_build_dependencies() {
    with_dependency(
        BuildDirUse::Exclusive,
        UserIntent::Build,
        |runner, target_unit, _| {
            let host_unit = runner
                .bcx
                .unit_graph
                .keys()
                .find(|unit| {
                    unit.kind == CompileKind::Host && !unit.is_local() && unit.target.is_lib()
                })
                .unwrap()
                .clone();
            assert_eq!(host_unit.pkg.package_id(), target_unit.pkg.package_id());
            assert!(
                prepare_fresh_storage(runner, &host_unit)
                    .unwrap()
                    .repair
                    .is_some()
            );
            runner
                .files
                .as_mut()
                .unwrap()
                .host
                .skip_build_lock_for_test(SkippedLock::NfsRoot);
            assert!(
                prepare_fresh_storage(runner, &host_unit)
                    .unwrap()
                    .repair
                    .is_none()
            );
            assert!(
                prepare_fresh_storage(runner, target_unit)
                    .unwrap()
                    .repair
                    .is_some()
            );
        },
    );
}

#[test]
fn fresh_repair_requires_directory_exclusion() {
    for locking in [BuildDirUse::Exclusive, BuildDirUse::FineGrained] {
        with_dependency(locking, UserIntent::Build, |runner, unit, target| {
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
                    assert_eq!(publisher.repair.is_some(), can_repair);
                    assert!(publisher.hash.is_none());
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
        with_dependency(locking, UserIntent::Build, |runner, unit, target| {
            let reference = runner.files().output_hash_path(unit);
            let storage = runner.files().shared_storage().unwrap();
            crate::compiler::shared_storage::SharedStorage::write_test_output(
                runner.files().out_dir(unit).join("libfoo.rlib"),
                "artifact",
            );
            let hash = storage
                .insert_or_dedup_out_dir(&runner.files().out_dir(unit))
                .unwrap();
            fs::write(&reference, &hash).unwrap();
            for skipped in lock_outcomes(runner) {
                if let Some(skipped) = skipped {
                    skip_target_lock(runner, target, skipped);
                }
                let candidate = prepare_fresh_storage(runner, unit).unwrap();
                assert!(candidate.repair.is_none());
                assert_eq!(candidate.hash.unwrap(), hash);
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

#[cfg(target_os = "linux")]
#[test]
fn recovery_keeps_the_callers_jobserver() {
    with_dependency(
        BuildDirUse::FineGrained,
        UserIntent::Check { test: false },
        |peer, _, _| {
            // The peer's readers prevent the check from writing its units.
            let mut runner = BuildRunner::new(peer.bcx).unwrap();
            runner.jobserver = Client::new(1).unwrap();
            let token = runner.jobserver.acquire().unwrap();
            let exec: Arc<dyn Executor> = Arc::new(crate::compiler::DefaultExecutor);
            let BuildAttemptOutcome::RetryExclusively { jobserver, .. } =
                runner.compile_attempt(&exec, None).unwrap()
            else {
                panic!("expected the reader conflict to require a retry");
            };
            assert_eq!(jobserver.available().unwrap(), 0);
            drop(token);
            assert_eq!(jobserver.available().unwrap(), 1);
        },
    );
}

#[test]
fn recovery_requires_every_layout() {
    for kind in [
        CompileKind::Host,
        CompileKind::Target(CompileTarget::new(env!("RUST_HOST_TARGET"), false).unwrap()),
    ] {
        with_dependency(BuildDirUse::Exclusive, UserIntent::Build, |runner, _, _| {
            let path = runner
                .files()
                .layout(kind)
                .build_dir()
                .build()
                .parent()
                .unwrap()
                .join(".cargo-build-lock");
            let file = || fs::File::open(runner.bcx.ws.root().join("Cargo.toml")).unwrap();
            for (skipped, name) in [
                (SkippedLock::NfsRoot, "the directory is on NFS"),
                (
                    SkippedLock::NfsFile { _file: file() },
                    "the lock file is on NFS",
                ),
                (
                    SkippedLock::UnsupportedOperation { _file: file() },
                    "the filesystem does not support locking",
                ),
            ] {
                let files = runner.files.as_mut().unwrap();
                let layout = match kind {
                    CompileKind::Host => &mut files.host,
                    CompileKind::Target(target) => files.target.get_mut(&target).unwrap(),
                };
                layout.skip_build_lock_for_test(skipped);
                assert!(matches!(
                    runner.guard_budget(usize::MAX),
                    GuardBudget::ByProbe { .. } | GuardBudget::Unlimited
                ));
                let err = runner
                    .require_exclusive(&RetryReason::DescriptorPressure)
                    .unwrap_err();
                let message = err.to_string();
                assert!(message.contains(name), "{message}");
                assert!(message.contains(&path.display().to_string()), "{message}");
                assert!(
                    message.contains("insufficient file descriptors"),
                    "{message}"
                );
            }
        });
    }
}

#[test]
fn shared_output_paths_are_classified() {
    let intent = UserIntent::Doc {
        deps: false,
        json: false,
    };
    with_dependency(BuildDirUse::FineGrained, intent, |runner, lib, _| {
        let units = &runner.bcx.unit_graph;
        let bin = units
            .keys()
            .find(|u| u.mode.is_doc() && u.target.is_bin())
            .unwrap();
        let check = units
            .keys()
            .find(|u| !u.mode.is_doc() && u.target.is_lib())
            .unwrap();
        assert_eq!(lib.pkg.package_id(), bin.pkg.package_id());
        assert_eq!(lib.pkg.package_id(), check.pkg.package_id());
        assert!(!lib.is_local());
        let files = runner.files();
        assert_eq!(files.out_dir(lib), files.out_dir(bin));
        assert_eq!(files.output_hash_path(lib), files.output_hash_path(bin));
        assert_eq!(files.build_unit_lock(lib), files.build_unit_lock(bin));
        let keys = runner.locks.keys().unwrap();
        let key = |unit: &Unit| keys.key(runner.bcx.unit_to_index[unit]);
        assert_eq!(key(lib), key(bin));
        assert_ne!(key(lib), key(check));
        assert_ne!(
            files.fingerprint_file_path(lib, ""),
            files.fingerprint_file_path(bin, "")
        );
        assert_ne!(files.message_cache_path(lib), files.message_cache_path(bin));
        assert_ne!(files.out_dir(lib), files.out_dir(check));
        assert_ne!(files.output_hash_path(lib), files.output_hash_path(check));
        assert_ne!(files.build_unit_lock(lib), files.build_unit_lock(check));
    });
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
    intent: UserIntent,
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
        ("vendor/foo/src/bin/tool.rs", "fn main() {}"),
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
    let docs = intent.is_doc();
    let mut options = CompileOptions::new(&gctx, intent).unwrap();
    if docs {
        options.spec = Packages::Packages(vec!["foo".to_string()]);
        options.filter = CompileFilter::new(
            LibRule::True,
            FilterRule::All,
            FilterRule::none(),
            FilterRule::none(),
            FilterRule::none(),
        );
    }
    options.build_config.requested_kinds = vec![CompileKind::Target(target)];
    let interner = UnitInterner::new();
    let bcx = create_bcx(&ws, &options, &interner, None).unwrap();
    let mut runner = BuildRunner::new(&bcx).unwrap();
    let _cache_lock = gctx
        .acquire_package_cache_lock(CacheLockMode::Shared)
        .unwrap();
    runner.lto = crate::compiler::lto::generate(&bcx).unwrap();
    runner.prepare_units().unwrap();
    if locking == BuildDirUse::FineGrained {
        let keys = crate::compiler::inspection::UnitKeys::register(&runner);
        let budget = runner.guard_budget(keys.len());
        assert!(runner.locks.inspect(keys, budget).unwrap().is_none());
    }
    let unit = bcx
        .unit_graph
        .keys()
        .find(|unit| {
            unit.kind == CompileKind::Target(target)
                && !unit.is_local()
                && unit.target.is_lib()
                && unit.mode.is_doc() == docs
        })
        .unwrap();
    assert_eq!(unit.kind, CompileKind::Target(target));
    fs::create_dir_all(runner.files().fingerprint_dir(unit)).unwrap();
    let out = runner.files().out_dir(unit);
    fs::create_dir_all(&out).unwrap();
    test(&mut runner, unit, target);
}
