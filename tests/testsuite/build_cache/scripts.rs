//! Trusted workspace scripts. A matching command alone is insufficient.

use crate::prelude::*;
use cargo_test_support::{Execs, Project, project};

const SCRIPT: &str = r#"
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let text = std::fs::read_to_string("inputs/value").unwrap();
    let mode = std::env::var("SCRIPT_MODE").unwrap_or("default".into());
    std::fs::create_dir_all(out.join("gen/empty")).unwrap();
    std::fs::write(out.join("gen/text"), text).unwrap();
    println!("cargo:rerun-if-changed=inputs");
    println!("cargo:rerun-if-env-changed=SCRIPT_MODE");
    println!("cargo:rustc-env=VALUE={mode}");
    println!("cargo:warning=generated library");
    eprintln!("script message");
}
"#;

const RUN: &str = "[RUNNING] [..]/out/build_script_build[..]";
const RECORDED: &str = "[..]recorded script cache candidate[..]";

fn fixture(root: &str, script: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"
                [workspace]
                members = ["generator"]
                [dependencies]
                generator = {path = "generator"}
                [profile.dev]
                trim-paths = "all"
                incremental = false
            "#,
        )
        .file("src/main.rs", r#"fn main(){ println!("{}",generator::VALUE); }"#)
        .file(
            "generator/Cargo.toml",
            r#"
                [package]
                name = "generator"
                version = "0.1.0"
                edition = "2021"
            "#,
        )
        .file(
            "generator/src/lib.rs",
            r#"pub const VALUE: &str = concat!(env!("VALUE"), " ", include_str!(concat!(env!("OUT_DIR"), "/gen/text")));"#,
        )
        .file("generator/build.rs", script)
        .file("generator/inputs/value", "one")
        .build()
}

fn build(p: &Project) -> Execs {
    let mut cmd = p.cargo("build -v -Zbuild-cache -Zbuild-cache-script=generator");
    cmd.masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env_remove("SCRIPT_MODE")
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        );
    cmd
}

#[cargo_test]
fn trusted_scripts() {
    for root in ["seed", "other location"] {
        build(&fixture(root, SCRIPT))
            .with_stderr_contains(RUN)
            .with_stderr_contains(RECORDED)
            .run();
    }
}

#[cargo_test]
fn no_implicit_trust() {
    let p = fixture("untrusted", SCRIPT);
    p.cargo("build -v -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .arg("--config")
        .arg(r#"unstable.build-cache-script="generator""#)
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        )
        .with_stderr_contains(RUN)
        .with_stderr_does_not_contain(RECORDED)
        .run();
}

#[cargo_test]
fn aliases_cannot_grant_trust() {
    let p = fixture("aliases", SCRIPT);
    p.change_file(
        ".cargo/config.toml",
        r#"
            [alias]
            implicit = "build -Zbuild-cache -Zbuild-cache-script=generator"
            nested = "implicit"
            ordinary = "build -Zbuild-cache"
        "#,
    );
    for alias in ["implicit", "nested"] {
        p.cargo(alias)
            .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
            .with_status(101)
            .with_stderr_contains("[ERROR] pass `-Zbuild-cache-script` before the alias or invoke the built-in command directly")
            .run();
    }
    p.cargo("-Zbuild-cache-script=generator ordinary")
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        )
        .with_stderr_contains(RECORDED)
        .run();
}

#[cargo_test]
fn rejected_effects() {
    for (root, script) in [
        (
            "no-watch",
            SCRIPT.replace("cargo:rerun-if-changed=inputs", "cargo:warning=no watches"),
        ),
        (
            "escape",
            SCRIPT.replace("changed=inputs", "changed=../inputs"),
        ),
        (
            "private",
            SCRIPT.replace(
                r#"eprintln!("script message")"#,
                r#"eprintln!("{}",out.display())"#,
            ),
        ),
        (
            "unknown",
            SCRIPT.replace("cargo:warning=generated library", "cargo:info=value"),
        ),
        (
            "mutated",
            SCRIPT.replace(
                "let mode =",
                r#"std::fs::write("inputs/value","edited").unwrap(); let mode ="#,
            ),
        ),
    ] {
        build(&fixture(root, &script))
            .with_stderr_contains(RUN)
            .with_stderr_does_not_contain(RECORDED)
            .run();
    }
}
