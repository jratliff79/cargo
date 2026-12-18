//! Observations made during unit planning.

use super::*;

fn check(p: &Project, flags: &[&str]) -> String {
    let output = p
        .cargo("check")
        .args(flags)
        .masquerade_as_nightly_cargo(&["fine-grain-locking", "mtime-on-use"])
        .env(
            "CARGO_LOG",
            "cargo::compiler::custom_build=debug,cargo::compiler::fingerprint=debug",
        )
        .build_command()
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    stderr
}

#[cargo_test]
fn failed_dependency_leaves_parent_untouched() {
    let p = parent_and_dependency_project(DependencyKind::Path);
    let check = || {
        let mut exec = p.cargo("check -Zfine-grain-locking -Zmtime-on-use");
        exec.masquerade_as_nightly_cargo(&["fine-grain-locking", "mtime-on-use"])
            .env("VARIANT", "old");
        exec
    };
    check().run();
    let hash = UnitFiles::find(&p.build_dir(), "p").fingerprint_hash();
    p.build_dir().move_into_the_past();
    let modified = || fs::metadata(&hash).unwrap().modified().unwrap();
    let old = modified();

    p.change_file("d/src/lib.rs", "compile_error!(\"broken dependency\");");
    check()
        .with_status(101)
        .with_stderr_contains("[ERROR] broken dependency")
        .run();
    assert_eq!(modified(), old);
}

#[cargo_test(
    nightly,
    reason = "rustdoc scrape examples and dep-info flags are unstable"
)]
fn failed_doc_scrape_allows_finalization() {
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project()
            .file("src/lib.rs", "pub fn example() {}")
            .file("examples/broken.rs", "fn main() { missing(); }")
            .build();
        p.cargo("doc -Zrustdoc-scrape-examples -Zrustdoc-depinfo")
            .args(locking.args())
            .masquerade_as_nightly_cargo(&[
                "fine-grain-locking",
                "rustdoc-scrape-examples",
                "rustdoc-depinfo",
            ])
            .with_stderr_contains(r#"[WARNING] failed to scan example "broken" in package `foo` for example code usage"#)
            .run();
        assert!(p.root().join("target/doc/foo/index.html").is_file());
    }
}

#[cargo_test]
fn forced_rebuild_skips_touch() {
    for locking in [Locking::Directory, Locking::PerUnit] {
        let p = project().file("src/lib.rs", "").build();
        let mut flags = locking.args().to_vec();
        check(&p, &flags);
        flags.push("-Zmtime-on-use");
        let fresh = check(&p, &flags);
        assert_eq!(fresh.matches("mtime-on-use forcing").count(), 1, "{fresh}");
        p.cargo("fix --lib --allow-no-vcs -v")
            .args(&flags)
            .masquerade_as_nightly_cargo(&["fine-grain-locking", "mtime-on-use"])
            .env("CARGO_LOG", "cargo::compiler::fingerprint=debug")
            .with_stderr_contains("[DIRTY] foo [..]: forced")
            .with_stderr_contains("[CHECKING] foo [..]")
            .with_stderr_does_not_contain("[..]mtime-on-use forcing[..]")
            .run();
    }
}

#[cargo_test]
fn recursive_busy_input_has_no_reads() {
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            d = { path = "d" }
        "#,
        )
        .file("src/lib.rs", "")
        .file("src/main.rs", "fn main() {}")
        .file(
            "d/Cargo.toml",
            &cargo_test_support::basic_manifest("d", "0.1.0"),
        )
        .file("d/src/lib.rs", "")
        .build();
    check(&p, &["-Zfine-grain-locking"]);
    let pattern = p.build_dir().join("debug/build/d/*/fingerprint/lib-d");
    let path = glob::glob(pattern.to_str().unwrap())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let log = while_writing(&p, path.parent().unwrap().parent().unwrap(), || {});
    assert_eq!(log.matches("mtime-on-use forcing").count(), 3, "{log}");
}

/// Sharing a build directory does not by itself require serializing rustdoc.
#[cargo_test]
fn independent_doc_targets_run_in_parallel() {
    let p = project()
        .file("src/bin/first.rs", "fn main() {}")
        .file("src/bin/second.rs", "fn main() {}")
        .build();
    let controls = WrapperControls::new();
    let mut doc = cargo_doc(&p, &controls, "doc --no-deps --bins -j2");
    doc.env("WRAPPER_PAUSE", "first,second");
    let mut build = CargoProcess::spawn(doc, &controls);
    build.wait_entered("first");
    build.wait_entered("second");
    controls.resume("first");
    controls.resume("second");
    build.wait_success();
}

#[cargo_test]
fn replay_uses_previous_build_script_observation() {
    for locking in [Locking::Directory, Locking::PerUnit] {
        let flags = locking.args();
        let p = project()
            .file("src/lib.rs", "pub const VALUE: &str = env!(\"VALUE\");")
            .file(
                "build.rs",
                r#"
                fn main() {
                    println!("cargo:rerun-if-changed=build.rs");
                    println!("cargo:rustc-env=VALUE=one");
                }
            "#,
            )
            .build();
        check(&p, flags);
        let log = check(&p, flags);
        assert_eq!(
            log.matches("reading previous build script output").count(),
            1,
            "{log}"
        );
        assert!(!log.contains("Compiling foo"), "{log}");
    }
}

#[cargo_test]
fn script_snapshot_requires_run_guard() {
    use std::fs;
    let p = project()
        .file("src/lib.rs", "pub const VALUE: &str = env!(\"VALUE\");")
        .file(
            "build.rs",
            r#"
            fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                println!("cargo:rustc-env=VALUE=one");
            }
        "#,
        )
        .build();
    check(&p, &["-Zfine-grain-locking"]);
    let pattern = p.build_dir().join("debug/build/foo/*/run/stdout");
    let stdout = glob::glob(pattern.to_str().unwrap())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let run = stdout.parent().unwrap();
    let saved = run.join("stdout.saved");
    fs::rename(&stdout, &saved).unwrap();
    let log = while_writing(&p, run.parent().unwrap(), || {
        fs::rename(&saved, &stdout).unwrap()
    });
    assert_eq!(
        log.matches("reading previous build script output").count(),
        1,
        "{log}"
    );
    assert!(!log.contains("Compiling foo"), "{log}");
}

#[cargo_test]
fn shared_output_paths_are_classified() {
    Package::new("d", "1.0.0")
        .file("src/lib.rs", "pub fn api() {}")
        .file("src/bin/tool.rs", "fn main() {}")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            d = "1"
        "#,
        )
        .file("src/lib.rs", "")
        .build();
    let doc = || {
        let output = p.cargo("doc -p d --no-deps --lib --bins -Zfine-grain-locking -Zshared-object-storage -Zmtime-on-use")
            .masquerade_as_nightly_cargo(&["fine-grain-locking", "shared-object-storage", "mtime-on-use"])
            .env("CARGO_LOG", "cargo::compiler::fingerprint=debug")
            .build_command()
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        stderr
    };
    doc();
    let marker = |name: &str| {
        let pattern = p
            .build_dir()
            .join(format!("debug/build/d/*/fingerprint/{name}"));
        glob::glob(pattern.to_str().unwrap())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
    };
    let lib = marker("doc-lib-d");
    let bin = marker("doc-bin-tool");
    let check = marker("lib-d");
    let unit_dir = |path: &std::path::Path| path.parent().unwrap().parent().unwrap().to_owned();
    let dir = unit_dir(&lib);
    assert_ne!(dir, unit_dir(&check));
    assert_ne!(lib, bin);
    for path in ["out", "fingerprint/output-hash", ".lock"] {
        assert_eq!(dir.join(path), unit_dir(&bin).join(path));
        assert!(dir.join(path).exists(), "{path}");
    }
    let lookup_count = |log: &str| {
        log.lines()
            .filter(|line| {
                line.contains("checking unit output reference")
                    && log_contains(line, dir.to_str().unwrap())
            })
            .count()
    };
    let warm = doc();
    assert_eq!(lookup_count(&warm), 1, "{warm}");
    std::fs::remove_file(bin).unwrap();
    let mixed = doc();
    assert_eq!(lookup_count(&mixed), 0, "{mixed}");
    assert!(
        !mixed
            .lines()
            .any(|line| line.contains("mtime-on-use forcing") && line.contains("doc-lib-d")),
        "{mixed}"
    );
}

#[cargo_test]
fn touch_fresh_script_run() {
    let p = project()
        .file("src/lib.rs", "")
        .file(
            "build.rs",
            r#"fn main() { println!("cargo:rerun-if-changed=build.rs"); }"#,
        )
        .build();
    for locking in [Locking::Directory, Locking::PerUnit] {
        let flags = locking.args();
        check(&p, flags);
        let mut hashes =
            p.glob("target/debug/build/foo/*/fingerprint/run-build-script-build-script-build");
        let hash = hashes.next().unwrap().unwrap();
        assert!(hashes.next().is_none());
        hash.move_into_the_past();
        let modified = || fs::metadata(&hash).unwrap().modified().unwrap();
        let old = modified();
        let mut enabled = flags.to_vec();
        enabled.push("-Zmtime-on-use");
        let log = check(&p, &enabled);
        assert!(
            log.lines().any(|line| line.contains("mtime-on-use forcing")
                && line.contains("run-build-script-build-script-build")),
            "{log}"
        );
        assert!(modified() > old);
    }
}

#[cargo_test]
fn touch_only_accepted_fingerprint() {
    for locking in [Locking::Directory, Locking::PerUnit] {
        let flags = locking.args();
        let p = project().file("src/lib.rs", "").build();
        let mut enabled = flags.to_vec();
        enabled.push("-Zmtime-on-use");
        let touches = |flags: &[&str]| check(&p, flags).matches("mtime-on-use forcing").count();
        assert_eq!(touches(&enabled), 0);
        let hash = UnitFiles::find(&p.build_dir(), "foo").fingerprint_hash();
        hash.move_into_the_past();
        let modified = || fs::metadata(&hash).unwrap().modified().unwrap();
        let old = modified();
        assert_eq!(touches(flags), 0);
        assert_eq!(modified(), old);
        assert_eq!(touches(&enabled), 1);
        assert!(modified() > old);

        p.build_dir().move_into_the_past();
        p.change_file("src/lib.rs", "pub fn changed() {}");
        assert_eq!(touches(&enabled), 0);
        assert_eq!(touches(&enabled), 1);
    }
}

/// A peer is updating a unit between our planning probe and exclusive
/// directory recovery. Finish the peer's publication only on seeing the
/// retry, so an unprotected read would see the incomplete installation.
fn while_writing(p: &Project, dir: &Path, publish: impl FnOnce()) -> String {
    let directory = UnitReader::lock(&p.build_dir().join("debug/.cargo-build-lock"));
    let unit = Probe::Exclusive.try_lock(&dir.join(".lock")).unwrap();
    let controls = WrapperControls::new();
    let mut cmd = p.cargo("check -v -Zfine-grain-locking -Zmtime-on-use");
    cmd.masquerade_as_nightly_cargo(&["fine-grain-locking", "mtime-on-use"])
        .env(
            "CARGO_LOG",
            "cargo::compiler::custom_build=debug,cargo::compiler::fingerprint=debug",
        );
    let mut child = CargoProcess::spawn(cmd, &controls);
    child.wait_for_stderr("Retrying");
    let stderr = child.stderr();
    assert!(
        !stderr.contains("reading previous build script output"),
        "{stderr}"
    );
    assert!(!stderr.contains("fingerprint at:"), "{stderr}");
    assert!(!stderr.contains("mtime-on-use forcing"), "{stderr}");

    publish();
    drop(unit);
    drop(directory);
    let CargoExit { status, stderr } = child.wait();
    assert!(status.success(), "{stderr}");
    stderr
}
