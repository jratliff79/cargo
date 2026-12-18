//! Directory lock requests and their lifetimes.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum DirectoryLock {
    Absent,
    Exclusive,
    Released,
    Shared,
}

/// Probe without creating missing files. Each probe closes its own descriptor
/// before the next one so it cannot influence the result.
fn assert_directory_lock(path: &Path, expected: DirectoryLock) {
    if expected == DirectoryLock::Absent {
        assert!(!path.try_exists().unwrap(), "unexpected {}", path.display());
        return;
    }
    assert_eq!(
        Probe::Shared.try_lock(path).is_some(),
        expected != DirectoryLock::Exclusive,
        "{path:?}"
    );
    assert_eq!(
        Probe::Exclusive.try_lock(path).is_some(),
        expected == DirectoryLock::Released,
        "{path:?}"
    );
}

fn check_directory_locks(
    wrapper: &Path,
    command: &str,
    build_root: &str,
    profile: &str,
    artifact: DirectoryLock,
) {
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file("src/lib.rs", "")
            .file("build.rs", "fn main() {}")
            .build();
        let controls = WrapperControls::new();
        let mut cmd = cargo(&p, wrapper, &controls, command);
        cmd.env("WRAPPER_PAUSE", "build_script_build")
            .env("CARGO_BUILD_BUILD_DIR", p.root().join(build_root))
            .args(locking.args());
        let mut profiles = vec![PathBuf::from(profile)];
        if build_root != "target" {
            let host = cargo_test_support::rustc_host();
            cmd.arg("--target").arg(host);
            profiles.push(Path::new(host).join(profile));
        }
        let mut process = CargoProcess::spawn(cmd, &controls);
        process.wait_entered("build_script_build");
        let build = match locking {
            Locking::Directory => DirectoryLock::Exclusive,
            Locking::PerUnit => DirectoryLock::Shared,
        };
        let mut held = Vec::new();
        for dir in profiles {
            let dest = p.root().join("target").join(&dir);
            let build_dest = p.root().join(build_root).join(&dir);
            for (path, expected) in [
                (build_dest.join(".cargo-build-lock"), build),
                (dest.join(".cargo-lock"), DirectoryLock::Shared),
                (dest.join(".cargo-artifact-lock"), artifact),
            ] {
                assert_directory_lock(&path, expected);
                if expected != DirectoryLock::Absent {
                    held.push(path);
                }
            }
        }
        controls.resume("build_script_build");
        process.wait_success();
        for path in held {
            assert_directory_lock(&path, DirectoryLock::Released);
        }
    }
}

#[cargo_test]
fn directory_lock_intent_matrix() {
    if !locking_supported() {
        return;
    }
    const LOCKS: [&str; 3] = [".cargo-build-lock", ".cargo-lock", ".cargo-artifact-lock"];
    let wrapper = recording_wrapper();
    for (command, root, profile) in [
        ("build", "target", "debug"),
        ("test --no-run", "intermediate", "debug"),
        ("doc", "target/intermediate", "debug"),
        ("test --doc", "target", "debug"),
        ("bench --no-run", "target", "release"),
    ] {
        check_directory_locks(&wrapper, command, root, profile, DirectoryLock::Exclusive);
    }

    for locking in [Locking::Directory, Locking::PerUnit] {
        for command in [
            "build --unit-graph -Zunstable-options",
            "clean",
            "clean --profile dev",
            "clean --doc",
        ] {
            let p = project().file("src/lib.rs", "").build();
            if matches!(command, "clean" | "clean --profile dev") {
                // These commands remove the lock paths. Make an attempt to
                // open any of them as a file fail before it can be deleted.
                for lock in LOCKS {
                    fs::create_dir_all(p.build_dir().join("debug").join(lock)).unwrap();
                }
            }
            p.cargo(command)
                .args(locking.args())
                .masquerade_as_nightly_cargo(&["unit graph", "fine-grain-locking"])
                .run();
            for lock in LOCKS {
                assert_directory_lock(
                    &p.root().join("target/debug").join(lock),
                    DirectoryLock::Absent,
                );
            }
        }

        let p = project().file("src/main.rs", "fn main() {}").build();
        let controls = WrapperControls::new();
        let dest = p.root().join("target/release");
        fs::create_dir_all(&dest).unwrap();
        let artifact = dest.join(".cargo-artifact-lock");
        File::create(&artifact).unwrap();
        let holder = UnitReader::lock(&artifact);
        let mut cmd = cargo(
            &p,
            &wrapper,
            &controls,
            "install --path . --dry-run -Zunstable-options",
        );
        cmd.args(locking.args());
        let mut process = CargoProcess::spawn(cmd, &controls);
        process.wait_for_stderr("Blocking waiting for file lock on artifact directory");
        assert_directory_lock(
            &dest.join(".cargo-build-lock"),
            match locking {
                Locking::Directory => DirectoryLock::Exclusive,
                Locking::PerUnit => DirectoryLock::Shared,
            },
        );
        assert_directory_lock(&dest.join(".cargo-lock"), DirectoryLock::Shared);
        drop(holder);
        process.wait_success();
        assert!(controls.invocations().is_empty());
    }
}

#[cargo_test]
fn unused_artifact_preserves_legacy_lock() {
    if !locking_supported() {
        return;
    }
    let wrapper = recording_wrapper();
    check_directory_locks(
        &wrapper,
        "check",
        "intermediate",
        "debug",
        DirectoryLock::Absent,
    );
    check_directory_locks(
        &wrapper,
        "check --timings",
        "intermediate",
        "debug",
        DirectoryLock::Exclusive,
    );
}

#[cargo_test]
fn scoped_clean_requires_exclusive_access() {
    if !locking_supported() {
        return;
    }
    for (lock, description) in [
        (".cargo-build-lock", "build directory"),
        (".cargo-artifact-lock", "artifact directory"),
    ] {
        let p = project().file("src/lib.rs", "").build();
        let host = cargo_test_support::rustc_host();
        p.cargo("build --target").arg(host).run();
        let dest = p.root().join("target").join(host).join("debug");
        let unit = UnitFiles::find(dest.parent().unwrap(), "foo");
        let output = unit.unit_dir.join("out");
        for command in ["clean -p foo --dry-run", "clean -p foo"] {
            let controls = WrapperControls::new();
            let holder = UnitReader::lock(&dest.join(lock));
            let mut cmd = p.cargo(command);
            cmd.arg("--target")
                .arg(host)
                .arg("-Zfine-grain-locking")
                .masquerade_as_nightly_cargo(&["fine-grain-locking"]);
            let mut clean = CargoProcess::spawn(cmd, &controls);
            clean.wait_for_stderr(&format!("Blocking waiting for file lock on {description}"));
            assert!(output.exists());
            drop(holder);
            clean.wait_success();
            assert_eq!(output.exists(), command.contains("--dry-run"));
            assert!(!unit.lock().exists());
        }
    }
}
