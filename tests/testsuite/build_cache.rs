//! Reuse across private build directories.

use crate::prelude::*;
use cargo_test_support::registry::Package;
use cargo_test_support::{Project, project};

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
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", regdep::value()); }"#,
        )
        .build()
}

#[cargo_test]
fn compare_registry_inputs() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { option_env!("LIB_INPUT").unwrap_or("unset") }"#,
        )
        .publish();
    let build = |dir: &str| {
        let mut cmd = app(dir).cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]");
        cmd
    };
    build("first")
        .with_stderr_contains("[..]build cache miss[..]")
        .run();
    build("some space")
        .with_stderr_contains("[..]build cache predicted hit[..]")
        .run();
    build("empty")
        .env("LIB_INPUT", "")
        .with_stderr_contains("[..]build cache miss[..]")
        .run();
}
