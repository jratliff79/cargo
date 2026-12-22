//! Reuse of crates below a package that builds a native library.

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

const NATIVE: &str = "[RUNNING] [..]rustc --crate-name native_sys [..]";
const REGDEP: &str = "[RUNNING] [..]rustc --crate-name regdep [..]";

/// A build script that places a library in a directory below `OUT_DIR`, or in
/// `NATIVE_DIR`, and announces the directory with the prefix `NATIVE_KIND`.
const SCRIPT: &str = r#"
    use std::path::PathBuf;

    fn main() {
        let dir = std::env::var_os("NATIVE_DIR").map_or_else(
            || PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("lib"),
            PathBuf::from,
        );
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::write(dir.join("libnative.a"), "!<arch>\n").unwrap();
        let version = std::env::var("NATIVE_VERSION").unwrap_or_default();
        std::fs::write(dir.join("nested/version"), version).unwrap();
        let kind = std::env::var("NATIVE_KIND").unwrap();
        println!("cargo::rustc-link-search={kind}{}", dir.display());
    }
"#;

fn publish(regdep: &str) {
    Package::new("native-sys", "0.1.0")
        .file("build.rs", SCRIPT)
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    Package::new("regdep", "0.1.0")
        .dep("native-sys", "0.1.0")
        .file("src/lib.rs", regdep)
        .publish();
}

const DEPENDENT: &str = "pub fn value() -> u32 { native_sys::value() }";

fn app(dir: &str) -> Project {
    project()
        .at(dir)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            regdep = "0.1.0"
        "#,
        )
        .file("src/lib.rs", "pub fn value() -> u32 { regdep::value() }")
        .build()
}

fn cargo(dir: &str, command: &str) -> Execs {
    let mut cmd = app(dir).cargo(command);
    cmd.args(&["-v", "-Zbuild-cache"])
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .env("NATIVE_KIND", "native=")
        // The package with the library itself is not shared.
        .with_stderr_contains(NATIVE);
    cmd
}

#[cargo_test]
fn dependent_of_a_native_library() {
    publish(DEPENDENT);
    for command in ["check", "build"] {
        cargo(&format!("{command}-seed"), command)
            .with_stderr_contains(REGDEP)
            .run();
        cargo(&format!("{command}-other"), command)
            .with_stderr_does_not_contain(REGDEP)
            .run();
    }
}

/// rustc can copy a native library into an rlib, but not into metadata.
#[cargo_test]
fn contents_of_the_native_directory() {
    publish(&format!(
        r#"#[link(name = "native", kind = "static")] extern "C" {{}} {DEPENDENT}"#
    ));
    let run = |dir: &str, command: &str, version: &str| {
        let mut cmd = cargo(dir, command);
        cmd.env("NATIVE_VERSION", version);
        cmd
    };
    run("check-seed", "check", "1")
        .with_stderr_contains(REGDEP)
        .run();
    run("check-edited", "check", "2")
        .with_stderr_does_not_contain(REGDEP)
        .run();
    run("build-seed", "build", "1")
        .with_stderr_contains(REGDEP)
        .run();
    run("build-edited", "build", "2")
        .with_stderr_contains(REGDEP)
        .run();
    run("build-same", "build", "1")
        .with_stderr_does_not_contain(REGDEP)
        .run();
}

/// Only the output of a build script is small enough to compare.
#[cargo_test]
fn native_directory_outside_the_build_directory() {
    publish(DEPENDENT);
    let run = |dir: &str, command: &str| {
        let mut cmd = cargo(dir, command);
        cmd.env("NATIVE_DIR", paths::root().join("external"));
        cmd
    };
    run("check-seed", "check").run();
    run("check-other", "check")
        .with_stderr_does_not_contain(REGDEP)
        .run();
    run("build-seed", "build").run();
    run("build-other", "build")
        .with_stderr_contains(REGDEP)
        .with_stderr_contains("[..]native-links[..]")
        .run();
}

/// Any other kind of directory can contain Rust libraries.
#[cargo_test]
fn search_path_for_rust_libraries() {
    publish(DEPENDENT);
    for (index, kind) in ["", "all=", "crate=", "dependency="].iter().enumerate() {
        for root in ["seed", "other"] {
            cargo(&format!("{root}-{index}"), "check")
                .env("NATIVE_KIND", kind)
                .with_stderr_contains(REGDEP)
                .with_stderr_contains("[..]native-links[..]")
                .run();
        }
    }
}
