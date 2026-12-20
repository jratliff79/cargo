//! Trusted workspace scripts. A matching command alone is insufficient.

use crate::prelude::*;
use cargo_test_support::paths::{self, CargoPathExt};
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
    let seed = fixture("seed", SCRIPT);
    build(&seed)
        .with_stderr_contains(RUN)
        .with_stderr_contains(RECORDED)
        .run();
    let other = fixture("other location", SCRIPT);
    build(&other)
        .arg("-v")
        .with_stderr_does_not_contain(RUN)
        .with_stderr_contains("[..]generated library[..]")
        .with_stderr_contains("[generator 0.1.0] script message")
        .run();
    other
        .process(other.bin("app"))
        .with_stdout_data("default one\n")
        .run();

    let Run { output, generated } = run_files(&other);
    let original = run_files(&seed);
    for name in ["stdout", "stderr"] {
        assert_eq!(
            seed.read_file(original.output.join(name)),
            other.read_file(output.join(name))
        );
    }
    assert_eq!(
        other.read_file(output.join("root-output")),
        generated.to_str().unwrap()
    );
    assert!(generated.join("gen/empty").is_dir());
    build(&other)
        .with_stderr_does_not_contain("[RUNNING] [..]")
        .run();

    // A real rerun sees the private writable output from the restore.
    other.change_file("generator/inputs/value", "two");
    build(&other)
        .with_stderr_contains(RUN)
        .with_stderr_contains("[..]script cache bypass: previous generated files[..]")
        .run();
    other
        .process(other.bin("app"))
        .with_stdout_data("default two\n")
        .run();

    // The earlier object still has the original contents.
    let third = fixture("third", SCRIPT);
    build(&third).with_stderr_does_not_contain(RUN).run();
    third
        .process(third.bin("app"))
        .with_stdout_data("default one\n")
        .run();
    build(&third)
        .env("SCRIPT_MODE", "")
        .with_stderr_contains(RUN)
        .run();
    third
        .process(third.bin("app"))
        .with_stdout_data(" one\n")
        .run();
}

struct Run {
    output: std::path::PathBuf,
    generated: std::path::PathBuf,
}

fn run_files(p: &Project) -> Run {
    let output = p
        .glob("target/debug/build/generator/*/run")
        .next()
        .unwrap()
        .unwrap();
    let generated = output.parent().unwrap().join("out");
    Run { output, generated }
}

#[cargo_test]
fn input_predicates() {
    build(&fixture("seed", SCRIPT))
        .with_stderr_contains(RUN)
        .run();
    build(&fixture("empty", SCRIPT))
        .env("SCRIPT_MODE", "")
        .with_stderr_contains(RUN)
        .run();
    build(&fixture("same", SCRIPT))
        .env("SCRIPT_MODE", "")
        .with_stderr_does_not_contain(RUN)
        .run();
    let added = fixture("added", SCRIPT);
    added.change_file("generator/inputs/missing", "");
    build(&added).with_stderr_contains(RUN).run();
    let changed = fixture("changed", SCRIPT);
    changed.change_file("generator/inputs/value", "other");
    build(&changed).with_stderr_contains(RUN).run();
    build(&fixture("original", SCRIPT))
        .with_stderr_does_not_contain(RUN)
        .run();
}

// Exercise transfers of script results in isolation. In particular, the
// peer injects corruption on the first object read. Keep the executable
// out of the cache so it cannot consume that fault.
fn build_with_uncached_executable(p: &Project) -> Execs {
    let mut cmd = build(p);
    cmd.arg("--config")
        .arg("profile.dev.build-override.debug=true");
    cmd
}

#[cargo_test]
fn shared_script_output() {
    let shared = paths::root().join("shared");
    build_with_uncached_executable(&fixture("seed", SCRIPT))
        .env("CARGO_STORAGE_DIR", &shared)
        .with_stderr_contains(RUN)
        .run();
    let local = paths::cargo_home().join("storage");
    local.rm_rf();
    let second = fixture("consumer", SCRIPT);
    build_with_uncached_executable(&second)
        .env("CARGO_STORAGE_DIR", &shared)
        .with_stderr_does_not_contain(RUN)
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("default one\n")
        .run();
    local.rm_rf();
    shared.join("cargo/v1/objects").rm_rf();
    build_with_uncached_executable(&fixture("incomplete", SCRIPT))
        .env("CARGO_STORAGE_DIR", &shared)
        .with_stderr_contains(RUN)
        .run();
}

#[cargo_test]
fn no_implicit_trust() {
    build(&fixture("seed", SCRIPT))
        .with_stderr_contains(RUN)
        .run();
    let p = fixture("untrusted", SCRIPT);
    p.change_file(
        ".cargo/config.toml",
        r#"[unstable]
build-cache-script = "generator"
"#,
    );
    p.cargo("build -v -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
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

#[cfg(unix)]
#[cargo_test]
fn verify_objects_from_provider() {
    use super::provider::{Fault, Server};

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    let run = |name| {
        let mut cmd = build_with_uncached_executable(&fixture(name, SCRIPT));
        cmd.env("CARGO_STORAGE_ENDPOINT", &socket);
        cmd
    };
    let local = paths::cargo_home().join("storage");
    run("seed").with_stderr_contains(RUN).run();
    local.rm_rf();
    run("restored").with_stderr_does_not_contain(RUN).run();
    local.rm_rf();
    // The library using the generated file can also be prefetched.
    // Damage the script's generated text specifically.
    let text = blake3::hash(b"one");
    assert_eq!(server.read(&format!("object/{text}")), b"one");
    server.fault(Fault::CorruptObject(text));
    run("corrupt").with_stderr_contains(RUN).run();
}

/// Recover the sources and the compiled library independently. Keep a
/// path-sensitive local executable and a watched script in the same graph.
#[cargo_test]
fn offline_build_from_an_empty_home() {
    use cargo_test_support::registry::Package;
    use std::fs;

    Package::new("portable", "1.0.0")
        .file("src/lib.rs", "pub const N: u32 = 42;")
        .publish();
    let shared = paths::root().join("provider");
    let project = |name| {
        let p = fixture(name, SCRIPT);
        let manifest = p
            .read_file("Cargo.toml")
            .replace("[dependencies]", "[dependencies]\nportable = '=1.0.0'");
        p.change_file("Cargo.toml", &manifest);
        p.change_file(
            "src/main.rs",
            r#"fn main() {
                println!("{} {} {}", portable::N, generator::VALUE, env!("CARGO_MANIFEST_DIR"));
            }"#,
        );
        p
    };
    let invoke = |p: &Project| {
        let mut cmd = p.cargo(
            "build -j1 -v -Zsource-cache -Zbuild-cache -Zbuild-cache-script=generator -Zshared-object-storage",
        );
        cmd.masquerade_as_nightly_cargo(&[
            "source-cache",
            "build-cache",
            "build-cache-script",
            "shared-object-storage",
            "fine-grain-locking",
        ])
        .env("CARGO_STORAGE_DIR", &shared)
        .env_remove("SCRIPT_MODE");
        cmd
    };
    let seed = project("seed");
    invoke(&seed)
        .with_stderr_contains(RUN)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name portable [..]")
        .run();
    let lock = seed.read_file("Cargo.lock");
    seed.root().rm_rf();
    for name in ["directory", "fine grained"] {
        let p = project(name);
        p.change_file("Cargo.lock", &lock);
        let home = p.root().join("home");
        fs::create_dir(&home).unwrap();
        fs::copy(
            paths::cargo_home().join("config.toml"),
            home.join("config.toml"),
        )
        .unwrap();
        let offline = || {
            let mut cmd = invoke(&p);
            cmd.arg("--locked")
                .arg("--offline")
                .env("CARGO_HOME", &home);
            if name == "fine grained" {
                cmd.arg("-Zfine-grain-locking");
            }
            cmd
        };
        offline()
            .with_stderr_does_not_contain("[DOWNLOADED] [..]")
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name portable [..]")
            .with_stderr_does_not_contain(RUN)
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(format!("42 default one [ROOT]/{name}\n"))
            .run();
        offline()
            .with_stderr_does_not_contain("[RUNNING] [..]")
            .run();
        p.change_file("generator/inputs/value", "changed");
        offline().with_stderr_contains(RUN).run();
        p.process(p.bin("app"))
            .with_stdout_data(format!("42 default changed [ROOT]/{name}\n"))
            .run();
    }
}
