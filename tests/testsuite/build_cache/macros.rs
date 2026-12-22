//! Inputs a procedural macro can read, and whether its expansions are
//! shared with another worktree.
//!
//! Every case builds the same sources in two worktrees that differ only in
//! the input under test. A shared result would be stale if that input matters.

use cargo_test_support::registry::Package;
use cargo_test_support::{Execs, Project, paths, project};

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
        .env("CARGO_STORAGE_BUILD_CACHE_HOST_LINK_ID", "fixture");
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
        Reuse::Local,
    );
    assert_value(&p, 17);
}

#[cargo_test]
fn file_relative_to_the_working_directory() {
    let p = build_twice(
        r#"std::fs::read_to_string("settings/limit").unwrap().parse().unwrap()"#,
        |p, value| p.change_file("settings/limit", value),
        Reuse::Local,
    );
    assert_value(&p, 17);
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
        Reuse::Local,
    );
    assert_value(&p, 17);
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
        Reuse::Local,
    );
    assert_value(&p, 17);
}

#[cargo_test]
fn directory_listing() {
    let p = build_twice(
        r#"std::fs::read_dir("settings").unwrap().count() as u32"#,
        |p, value| p.change_file(&format!("settings/{value}"), ""),
        Reuse::Local,
    );
    assert_value(&p, 1);
}

#[cargo_test]
fn network() {
    let p = build_twice(
        r#"u32::from(std::net::TcpStream::connect("127.0.0.1:9").is_ok())"#,
        |_, _| {},
        Reuse::Local,
    );
    assert_value(&p, 0);
}

#[cargo_test]
fn process() {
    let p = build_twice(
        r#"u32::from(std::process::Command::new("true").status().unwrap().success())"#,
        |_, _| {},
        Reuse::Local,
    );
    assert_value(&p, 1);
}

#[cargo_test]
fn environment_variable() {
    const BODY: &str = r#"std::env::var("PROBE_LIMIT").map_or(0, |v| v.parse().unwrap())"#;
    for (root, variable, reuse, expected) in [
        ("producer", Some("42"), Reuse::Local, 42),
        ("same", Some("42"), Reuse::Shared, 42),
        ("changed", Some("17"), Reuse::Local, 17),
        ("unset", None, Reuse::Local, 0),
    ] {
        let p = worktree(root, BODY);
        let mut cmd = cargo(&p, "build");
        if let Some(value) = variable {
            cmd.env("PROBE_LIMIT", value);
        }
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, expected);
    }
}

/// A build script links its executable, so the compiler starts a linker.
#[cargo_test]
fn build_script_expands_macro() {
    const PURE: &str = "42";
    const BODY: &str = r#"std::fs::read_to_string("settings/limit").unwrap().parse().unwrap()"#;
    let build = |root: &str, body: &str, limit: &str, reuse: Reuse| {
        let p = worktree(root, body);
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
        p.change_file("settings/limit", limit);
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, SCRIPT, reuse);
        cmd.run();
        p
    };
    build("producer", BODY, "42", Reuse::Local);
    assert_value(&build("other", BODY, "17", Reuse::Local), 17);
    build("pure producer", PURE, "42", Reuse::Local);
    assert_value(&build("pure other", PURE, "17", Reuse::Shared), 42);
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

/// A crate can load a macro that only its dependencies mention.
#[cargo_test]
fn reexported_registry_macro() {
    Package::new("derive", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                std::fs::read_to_string("settings/limit")
                    .unwrap_or("42".to_owned())
                    .parse()
                    .unwrap()
            }
            "#,
        )
        .publish();
    Package::new("facade", "1.0.0")
        .edition("2021")
        .dep("derive", "1.0.0")
        .file("src/lib.rs", "pub use derive::value;")
        .publish();
    for (root, reuse) in [("producer", Reuse::Local), ("other", Reuse::Local)] {
        let p = worktree(root, "0");
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace(r#"probe = { path = "../probe" }"#, r#"facade = "1.0.0""#),
        );
        p.change_file(
            "consumer/src/lib.rs",
            "pub fn value() -> u32 { facade::value!() }",
        );
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, CONSUMER, reuse);
        // The facade loads the same library without expanding the macro.
        expect(
            &mut cmd,
            "[RUNNING] [..]rustc --crate-name facade [..]",
            match root {
                "producer" => Reuse::Local,
                _ => Reuse::Shared,
            },
        );
        cmd.with_stderr_contains(
            "[NOTE] `consumer v0.1.0 ([ROOT]/[..]/consumer)` is not shared because \
             its macro (derive@1.0.0) used `[ROOT]/[..]/settings/limit`",
        );
        cmd.run();
    }
}

/// Expand a `macro_rules!` macro of a dependency before the compiler loads the
/// procedural macro.
const EXPAND_FIRST: &str = "rules::function!(text); pub fn value() -> u32 { probe::value!() }";

/// Expand it after that. The compiler visits function bodies in order.
const EXPAND_LAST: &str = "
    pub fn value() -> u32 { probe::value!() }
    pub fn late() -> String { rules::function!(text); text() }
";

/// Let the consumer use a macro that contains a format string. The compiler
/// looks for the source of such a macro when it expands.
fn use_declared_macro(p: &Project, rules: &str, source: &str) {
    p.change_file(
        "consumer/Cargo.toml",
        &format!(
            "{}\nrules = {{ path = '{rules}' }}\n",
            p.read_file("consumer/Cargo.toml").trim_end()
        ),
    );
    p.change_file("consumer/src/lib.rs", source);
}

const RULES_MANIFEST: &str = r#"
    [package]
    name = "rules"
    version = "0.1.0"
    edition = "2021"
"#;

const RULES: &str = r#"
    #[macro_export]
    macro_rules! function {
        ($name:ident) => { pub fn $name() -> String { format!("{:#x}", 1) } };
    }
"#;

#[cargo_test]
fn macro_declared_in_the_workspace() {
    for source in [EXPAND_FIRST, EXPAND_LAST] {
        let input = |p: &Project, _: &str| {
            p.change_file("rules/Cargo.toml", RULES_MANIFEST);
            p.change_file("rules/src/lib.rs", RULES);
            use_declared_macro(p, "../rules", source);
        };
        let p = build_twice("42", input, Reuse::Shared);
        // The comparison also needs the source.
        cargo(&p, "build")
            .args(&["--config", "build-cache.verify='macros'"])
            .args(&["--target-dir", "verify"])
            .with_stderr_contains(
                "[..]Verified restored macro expansions: 1 equal, 0 different, 0 not comparable",
            )
            .run();
    }
}

#[cargo_test]
fn macro_declared_outside_the_workspace() {
    let rules = project()
        .at("shared-rules")
        .file("Cargo.toml", RULES_MANIFEST)
        .file("src/lib.rs", r#"include!("../data/rules.rs");"#)
        .file("data/rules.rs", RULES)
        .build();
    let input =
        |p: &Project, _: &str| use_declared_macro(p, rules.root().to_str().unwrap(), EXPAND_LAST);
    build_twice("42", input, Reuse::Shared);
}

#[cargo_test]
fn macro_declared_in_generated_code() {
    let input = |p: &Project, _: &str| {
        p.change_file("rules/Cargo.toml", RULES_MANIFEST);
        p.change_file(
            "rules/build.rs",
            &format!(
                r##"
                fn main() {{
                    let dir = std::env::var_os("OUT_DIR").unwrap();
                    std::fs::write(std::path::Path::new(&dir).join("rules.rs"), r#"{}"#).unwrap();
                }}
                "##,
                RULES.replace("{:#x}", "{:x}")
            ),
        );
        p.change_file(
            "rules/src/lib.rs",
            r#"include!(concat!(env!("OUT_DIR"), "/rules.rs"));"#,
        );
        use_declared_macro(p, "../rules", EXPAND_LAST);
    };
    build_twice("42", input, Reuse::Shared);
}

/// The operating system cannot tell whether the compiler or a macro reads a
/// file of a dependency. Such a result is only valid for the same contents.
#[cargo_test]
fn file_in_a_dependency() {
    const READ: &str = r#"
        let package = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let workspace = std::path::Path::new(&package).parent().unwrap();
        let text = std::fs::read_to_string(workspace.join("rules/value.txt")).unwrap();
        text.trim().parse().unwrap()
    "#;
    let input = |value: &str| {
        let value = value.to_owned();
        move |p: &Project, _: &str| {
            p.change_file("rules/Cargo.toml", RULES_MANIFEST);
            p.change_file("rules/src/lib.rs", RULES);
            p.change_file("rules/value.txt", &value);
            use_declared_macro(p, "../rules", EXPAND_LAST);
        }
    };
    let p = build_twice(READ, input("42"), Reuse::Shared);
    assert_value(&p, 42);
    let p = worktree("changed", READ);
    input("17")(&p, "");
    cargo(&p, "build").with_stderr_contains(CONSUMER).run();
    assert_value(&p, 17);
}

/// The compiler inspects the links that lead to a registry package.
#[cargo_test]
fn linked_registry() {
    const EXPANDER: &str = "[RUNNING] [..]rustc --crate-name expander [..]";
    Package::new("derive", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                "42".parse().unwrap()
            }
            "#,
        )
        .publish();
    Package::new("expander", "1.0.0")
        .edition("2021")
        .dep("derive", "1.0.0")
        .file(
            "src/lib.rs",
            "mod nested; pub fn value() -> u32 { nested::value() }",
        )
        .file(
            "src/nested.rs",
            "pub fn value() -> u32 { derive::value!() }",
        )
        .publish();
    let original = paths::cargo_home();
    std::fs::create_dir_all(original.join("registry")).unwrap();
    let home = paths::home().join("linked");
    std::fs::create_dir(&home).unwrap();
    std::fs::copy(original.join("config.toml"), home.join("config.toml")).unwrap();
    std::os::unix::fs::symlink(original.join("registry"), home.join("registry")).unwrap();
    for (root, reuse) in [("producer", Reuse::Local), ("other", Reuse::Shared)] {
        let p = worktree(root, "0");
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace(r#"probe = { path = "../probe" }"#, r#"expander = "1.0.0""#),
        );
        p.change_file(
            "consumer/src/lib.rs",
            "pub fn value() -> u32 { expander::value() }",
        );
        let mut cmd = cargo(&p, "build");
        cmd.env("CARGO_HOME", &home);
        expect(&mut cmd, EXPANDER, reuse);
        cmd.run();
        assert_value(&p, 42);
    }
}

#[cargo_test]
fn explanation_names_the_input() {
    for (body, input) in [
        (
            r#"std::process::Command::new("true").output().unwrap().status.code().unwrap() as u32"#,
            "ran `[..]/true`",
        ),
        (
            r#"u32::from(std::net::TcpStream::connect("127.0.0.1:9").is_ok())"#,
            "opened a socket",
        ),
    ] {
        let p = worktree("explained", body);
        cargo(&p, "check")
            .with_stderr_contains(format!(
                "[NOTE] `consumer v0.1.0 ([ROOT]/explained/consumer)` is not shared because \
                 its macro (probe@0.1.0) {input}"
            ))
            .run();
    }
}

#[cargo_test]
fn report_names_the_input() {
    let p = worktree(
        "private",
        r#"std::fs::read_to_string("settings/limit").unwrap().parse().unwrap()"#,
    );
    p.change_file("settings/limit", "42");
    cargo(&p, "check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis", "build-cache"])
        .args(&["--config", "storage.history=true"])
        .run();
    let report = |format: &str| {
        let mut cmd = p.cargo(&format!("report cache -Zbuild-analysis {format}"));
        cmd.masquerade_as_nightly_cargo(&["build-analysis"]);
        cmd
    };
    report("")
        .with_stdout_contains("Not shared because of a macro")
        .with_stdout_contains(
            "[..] 1  consumer@0.1.0: its macro (probe@0.1.0) used `[ROOT]/private/settings/limit`",
        )
        .run();
    let output = report("--format json --redact").run();
    let output = String::from_utf8(output.stdout).unwrap();
    let json: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(json["withheld"][0]["jobs"], 1);
    assert!(json["withheld"][0]["input"]["file"].is_string());
    assert!(!output.contains("private"));
    assert!(!output.contains("probe"));
}

/// The policy for a library extends to macros that contain it.
#[cargo_test]
fn package_without_sharing() {
    let build = |root: &str, package: Option<&str>, reuse: Reuse| {
        let p = worktree(root, "helper::VALUE");
        p.change_file(
            "helper/Cargo.toml",
            r#"
            [package]
            name = "helper"
            version = "0.1.0"
            edition = "2021"
            "#,
        );
        p.change_file("helper/src/lib.rs", "pub const VALUE: u32 = 42;");
        let manifest = p.read_file("probe/Cargo.toml");
        p.change_file(
            "probe/Cargo.toml",
            &format!("{manifest}\n[dependencies]\nhelper = {{ path = \"../helper\" }}\n"),
        );
        if let Some(package) = package {
            let manifest = p.read_file("Cargo.toml");
            p.change_file(
                "Cargo.toml",
                &format!("{manifest}\n[workspace.build-cache.package.{package}]\nshare = false\n"),
            );
        }
        let mut cmd = cargo(&p, "build");
        expect(&mut cmd, CONSUMER, reuse);
        cmd.run();
        assert_value(&p, 42);
    };
    build("producer", None, Reuse::Local);
    build("shared", None, Reuse::Shared);
    build("local consumer", Some("consumer"), Reuse::Local);
    build("local macro", Some("probe"), Reuse::Local);
    build("local helper", Some("helper"), Reuse::Local);
}

/// Neither observation nor the environment check finds a name that a macro
/// computes. Only a rebuild with another environment does.
#[cargo_test]
fn verification_rejects_a_stale_expansion() {
    const BODY: &str = r#"
        let name = ["PROBE", "LIMIT"].join("_");
        std::env::var(name).map_or(0, |value| value.parse().unwrap())
    "#;
    let build = |root: &str, limit: &str| {
        let p = worktree(root, BODY);
        let mut cmd = cargo(&p, "build");
        cmd.env("PROBE_LIMIT", limit);
        (p, cmd)
    };
    let (_, mut cmd) = build("producer", "42");
    cmd.run();
    // This documents the limit of the other checks.
    let (stale, mut cmd) = build("stale", "17");
    cmd.with_stderr_does_not_contain(CONSUMER).run();
    assert_value(&stale, 42);

    let (verified, mut cmd) = build("verified", "17");
    cmd.args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(
            "[WARNING] a cached result of `consumer v0.1.0 ([ROOT]/verified/consumer)` \
             differs from a rebuild",
        )
        .with_stderr_contains("[..]can affect these macros: probe@0.1.0")
        .with_stderr_contains(CONSUMER)
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 1 different, 0 not comparable",
        )
        .run();
    assert_value(&verified, 17);
}

#[cargo_test]
fn verification_finds_dependence_on_the_location() {
    const BODY: &str = r#"std::env::var("CARGO_MANIFEST_DIR").unwrap().len() as u32"#;
    build_twice(BODY, |_, _| {}, Reuse::Shared);
    let p = worktree("a longer name", BODY);
    cargo(&p, "build")
        .args(&["--config", "build-cache.verify='macros'"])
        .with_stderr_contains(CONSUMER)
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 0 equal, 1 different, 0 not comparable",
        )
        .run();
    assert_value(&p, p.root().join("consumer").as_os_str().len() as u32);
}

/// Inputs that the request covers do not count as a difference.
#[cargo_test]
fn verification_accepts_covered_inputs() {
    const BODY: &str = r#"
        let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let path = std::path::Path::new(&root).join("limit");
        let limit: u32 = std::fs::read_to_string(path).unwrap().parse().unwrap();
        limit + std::env::var("PROBE_LIMIT").unwrap().parse::<u32>().unwrap()
    "#;
    for (root, incremental) in [
        ("producer", "0"),
        ("other", "0"),
        ("incremental producer", "1"),
        ("incremental other", "1"),
    ] {
        let p = worktree(root, BODY);
        p.change_file("consumer/limit", "40");
        p.change_file("consumer/build.rs", "fn main() { probe::value!(); }");
        let manifest = p.read_file("consumer/Cargo.toml");
        p.change_file(
            "consumer/Cargo.toml",
            &format!("{manifest}\n[build-dependencies]\nprobe = {{ path = \"../probe\" }}\n"),
        );
        // The compiler reports this variable in dep-info.
        p.change_file(
            "consumer/src/lib.rs",
            r#"pub fn value() -> u32 { probe::value!() + env!("AMBIENT").len() as u32 }"#,
        );
        let mut cmd = cargo(&p, "build");
        cmd.env("PROBE_LIMIT", "1")
            .env("AMBIENT", "x")
            .env("CARGO_INCREMENTAL", incremental)
            .args(&["--config", "build-cache.verify='macros'"]);
        match root {
            "other" => cmd
                .with_stderr_does_not_contain(CONSUMER)
                .with_stderr_does_not_contain(SCRIPT)
                .with_stderr_contains(
                    "[..]Verified restored macro expansions: 2 equal, 0 different, 0 not comparable",
                ),
            // The partitioning of the build script can differ.
            "incremental other" => cmd
                .with_stderr_does_not_contain(CONSUMER)
                .with_stderr_does_not_contain(SCRIPT)
                .with_stderr_contains(
                    "[..]Verified restored macro expansions: 1 equal, 0 different, 1 not comparable",
                ),
            _ => cmd.with_stderr_contains(
                "[WARNING] `build-cache.verify` had no restored macro expansions to compare",
            ),
        };
        cmd.run();
        assert_value(&p, 42);
    }
}

/// Cargo maps the sources of a registry package through their parent
/// directory, which also covers the macros that its dependencies declare. A
/// failure elsewhere in the build does not hide the summary.
#[cargo_test]
fn verification_of_a_registry_package() {
    Package::new("derive", "1.0.0")
        .edition("2021")
        .proc_macro(true)
        .file(
            "src/lib.rs",
            r#"
            #[proc_macro]
            pub fn value(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                "42".parse().unwrap()
            }
            "#,
        )
        .publish();
    Package::new("rules", "1.0.0")
        .file(
            "src/lib.rs",
            r#"
            #[macro_export]
            macro_rules! function {
                ($name:ident) => { pub fn $name() -> String { format!("{:#x}", 1) } };
            }
            "#,
        )
        .publish();
    Package::new("expander", "1.0.0")
        .edition("2021")
        .dep("derive", "1.0.0")
        .dep("rules", "1.0.0")
        .file(
            "src/lib.rs",
            r#"
            #[derive(Debug)] pub struct Value(pub u32);
            rules::function!(text);
            #[inline] pub fn value<T>(_: T) -> u32 { derive::value!() }
            "#,
        )
        .publish();
    let build = |root: &str, source: &str| {
        let p = worktree(root, "0");
        p.change_file(
            "consumer/Cargo.toml",
            &p.read_file("consumer/Cargo.toml")
                .replace(r#"probe = { path = "../probe" }"#, r#"expander = "1.0.0""#),
        );
        p.change_file("consumer/src/lib.rs", source);
        cargo(&p, "build")
    };
    build("producer", "pub fn value() -> u32 { expander::value(0) }").run();
    build("other", "pub fn value() -> u32 { missing() }")
        .args(&["--config", "build-cache.verify='macros'"])
        .with_status(101)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name expander [..]")
        .with_stderr_contains(
            "[..]Verified restored macro expansions: 1 equal, 0 different, 0 not comparable",
        )
        .run();
}
