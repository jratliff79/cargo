//! Inputs a procedural macro can read, and whether its expansions are
//! shared with another worktree.
//!
//! Every case builds the same sources in two worktrees that differ only in
//! the input under test. A shared result is stale if that input matters.

use cargo_test_support::{Execs, Project, project};

use crate::prelude::*;

const CONSUMER: &str = "[RUNNING] [..]rustc --crate-name consumer [..]";
const SCRIPT: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";

/// How the second worktree obtains the package that expands the macro.
#[derive(Clone, Copy)]
enum Reuse {
    Shared,
    Local,
}

/// Create a workspace where `probe::value!()` expands to the `u32` computed
/// by `body`. The package `consumer` expands it, and `app` prints it.
fn worktree(root: &str, body: &str) -> Project {
    project()
        .at(root)
        .file(
            "Cargo.toml",
            r#"
            [package]
            name = "app"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            consumer = { path = "consumer" }
            [profile.dev]
            debug = false
            incremental = false
            trim-paths = "all"
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", consumer::value()); }"#,
        )
        .file(
            "consumer/Cargo.toml",
            r#"
            [package]
            name = "consumer"
            version = "0.1.0"
            edition = "2021"
            [dependencies]
            probe = { path = "../probe" }
            "#,
        )
        .file(
            "consumer/src/lib.rs",
            "pub fn value() -> u32 { probe::value!() }",
        )
        .file(
            "probe/Cargo.toml",
            r#"
            [package]
            name = "probe"
            version = "0.1.0"
            edition = "2021"
            [lib]
            proc-macro = true
            "#,
        )
        .file(
            "probe/src/lib.rs",
            &format!(
                r#"
                #[proc_macro]
                pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{
                    let value: u32 = {{ {body} }};
                    value.to_string().parse().unwrap()
                }}
                "#
            ),
        )
        .build()
}

fn cargo(p: &Project, command: &str) -> Execs {
    let mut cmd = p.cargo(&format!("{command} -v -Zbuild-cache"));
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture")
        .env("CARGO_STORAGE_BUILD_CACHE_MACRO_ID", "fixture");
    cmd
}

fn expect(cmd: &mut Execs, unit: &str, reuse: Reuse) {
    match reuse {
        Reuse::Shared => cmd.with_stderr_does_not_contain(unit),
        Reuse::Local => cmd.with_stderr_contains(unit),
    };
}

fn assert_value(p: &Project, value: u32) {
    p.process(p.bin("app"))
        .with_stdout_data(&format!("{value}\n"))
        .run();
}

/// Build in one worktree and then in another. `input` prepares each of them.
/// Return the second for further checks.
fn build_twice(body: &str, input: impl Fn(&Project, &str), reuse: Reuse) -> Project {
    let producer = worktree("producer", body);
    input(&producer, "42");
    cargo(&producer, "build")
        .with_stderr_contains(CONSUMER)
        .run();
    let other = worktree("other", body);
    input(&other, "17");
    let mut cmd = cargo(&other, "build");
    expect(&mut cmd, CONSUMER, reuse);
    cmd.run();
    other
}

#[cargo_test]
fn pure_macro() {
    let p = build_twice("42", |_, _| {}, Reuse::Shared);
    assert_value(&p, 42);
}

#[cargo_test]
fn file_inside_the_package() {
    const BODY: &str = r#"
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let path = std::path::Path::new(&root).join("limit");
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    "#;
    let input = |p: &Project, _: &str| p.change_file("consumer/limit", "42");
    assert_value(&build_twice(BODY, input, Reuse::Shared), 42);

    let changed = worktree("changed", BODY);
    changed.change_file("consumer/limit", "17");
    cargo(&changed, "build")
        .with_stderr_contains(CONSUMER)
        .run();
    assert_value(&changed, 17);
}

#[cargo_test]
fn file_outside_the_package() {
    let p = build_twice(
        r#"
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let path = std::path::Path::new(&root).join("../settings/limit");
        std::fs::read_to_string(path).unwrap().parse().unwrap()
        "#,
        |p, value| p.change_file("settings/limit", value),
        Reuse::Shared,
    );
    // The result of the other worktree is stale.
    assert_value(&p, 42);
}

#[cargo_test]
fn file_relative_to_the_working_directory() {
    let p = build_twice(
        r#"std::fs::read_to_string("settings/limit").unwrap().parse().unwrap()"#,
        |p, value| p.change_file("settings/limit", value),
        Reuse::Shared,
    );
    // The result of the other worktree is stale.
    assert_value(&p, 42);
}

#[cargo_test]
fn file_read_by_another_thread() {
    let p = build_twice(
        r#"
        std::thread::spawn(|| std::fs::read_to_string("settings/limit").unwrap())
            .join()
            .unwrap()
            .parse()
            .unwrap()
        "#,
        |p, value| p.change_file("settings/limit", value),
        Reuse::Shared,
    );
    // The result of the other worktree is stale.
    assert_value(&p, 42);
}

#[cargo_test]
fn missing_file() {
    let p = build_twice(
        r#"if std::path::Path::new("settings/limit").exists() { 17 } else { 42 }"#,
        |p, value| {
            if value == "17" {
                p.change_file("settings/limit", value);
            }
        },
        Reuse::Shared,
    );
    // The result of the other worktree is stale.
    assert_value(&p, 42);
}

#[cargo_test]
fn directory_listing() {
    let p = build_twice(
        r#"std::fs::read_dir("settings").unwrap().count() as u32"#,
        |p, value| p.change_file(&format!("settings/{value}"), ""),
        Reuse::Shared,
    );
    assert_value(&p, 1);
}

#[cargo_test]
fn network() {
    let p = build_twice(
        r#"u32::from(std::net::TcpStream::connect("127.0.0.1:9").is_ok())"#,
        |_, _| {},
        Reuse::Shared,
    );
    assert_value(&p, 0);
}

#[cargo_test]
fn process() {
    let p = build_twice(
        r#"u32::from(std::process::Command::new("true").status().unwrap().success())"#,
        |_, _| {},
        Reuse::Shared,
    );
    assert_value(&p, 1);
}

#[cargo_test]
fn environment_variable() {
    const BODY: &str = r#"std::env::var("PROBE_LIMIT").map_or(0, |v| v.parse().unwrap())"#;
    for (root, value, reuse) in [
        ("producer", Some("42"), Reuse::Local),
        ("same", Some("42"), Reuse::Shared),
        // The remaining results are stale.
        ("changed", Some("17"), Reuse::Shared),
        ("unset", None, Reuse::Shared),
    ] {
        let p = worktree(root, BODY);
        let mut cmd = cargo(&p, "build");
        if let Some(value) = value {
            cmd.env("PROBE_LIMIT", value);
        }
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
    }
}

/// A build script links its executable, so the compiler starts a linker.
#[cargo_test]
fn build_script_expands_macro() {
    const BODY: &str = r#"
        std::fs::read_to_string("settings/limit").map_or(42, |v| v.parse().unwrap())
    "#;
    let build = |root: &str, limit: Option<&str>, reuse: Reuse| {
        let p = worktree(root, BODY);
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace("[dependencies]", "[build-dependencies]"),
        );
        p.change_file(
            "consumer/build.rs",
            r#"fn main() { println!("cargo::rustc-env=LIMIT={}", probe::value!()); }"#,
        );
        p.change_file(
            "consumer/src/lib.rs",
            r#"pub fn value() -> u32 { env!("LIMIT").parse().unwrap() }"#,
        );
        if let Some(limit) = limit {
            p.change_file("settings/limit", limit);
        }
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, SCRIPT, reuse);
        cmd.run();
        p
    };
    build("producer", Some("42"), Reuse::Local);
    let p = build("other", Some("17"), Reuse::Shared);
    // The result of the other worktree is stale.
    assert_value(&p, 42);
}

#[cargo_test]
fn check_expands_macro() {
    for (root, reuse) in [("producer", Reuse::Local), ("other", Reuse::Shared)] {
        let p = worktree(root, "42");
        let mut cmd = cargo(&p, "check");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
    }
}
