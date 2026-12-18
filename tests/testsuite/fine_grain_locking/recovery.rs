//! Progress and recovery when another build owns a conflicting key.

use super::*;

/// Planning a dependency of an earlier root must still honor a request
/// to rebuild that dependency as a root in its own right.
#[cargo_test]
fn fix_forces_roots_also_reached_as_dependencies() {
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nmembers=['before','later']\nresolver='2'",
        )
        .file(
            "before/Cargo.toml",
            &format!(
                "{}\n[dependencies]\nlater={{path='../later'}}",
                basic_manifest("before", "1.0.0")
            ),
        )
        .file("before/src/lib.rs", "pub fn f() { later::f() }")
        .file("later/Cargo.toml", &basic_manifest("later", "1.0.0"))
        .file("later/src/lib.rs", "pub fn f() {}")
        .build();
    p.cargo("check --workspace --lib").run();
    p.cargo("fix --workspace --lib --allow-no-vcs -v")
        .with_stderr_contains("[DIRTY] later [..]: forced")
        .with_stderr_contains("[DIRTY] before [..]: forced")
        .run();
}

#[cargo_test]
fn fix_has_one_exclusive_attempt() {
    let p = project()
        .file("src/lib.rs", "pub fn value() -> u32 { let mut x = 1; x }")
        .build();
    p.cargo("fix --allow-no-vcs -Zfine-grain-locking")
        .masquerade_as_nightly_cargo(&["fine-grain-locking"])
        .env("CARGO_LOG", "cargo::util::flock=trace")
        .with_stderr_does_not_contain("probing unit lock")
        .with_stderr_does_not_contain("build with exclusive directory access")
        .run();
    assert_eq!(
        p.read_file("src/lib.rs"),
        "pub fn value() -> u32 { let x = 1; x }"
    );
    assert_eq!(p.glob("target/debug/build/*/*/.lock").count(), 0);
}
