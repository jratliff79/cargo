//! Observations made during unit planning.

use super::*;

fn check(p: &Project, flags: &[&str]) -> String {
    let output = p
        .cargo("check")
        .args(flags)
        .masquerade_as_nightly_cargo(&["fine-grain-locking", "mtime-on-use"])
        .env("CARGO_LOG", "cargo::compiler::fingerprint=debug")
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
