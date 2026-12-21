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

#[cfg(unix)]
fn generator(root: &str, schema: &str, implementation: &str) -> Project {
    let script = r#"
fn main() {
    let package = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let schema = package.parent().unwrap().join("schema");
    let tool = std::env::var("GENERATOR_TOOL").unwrap();
    println!("cargo::rerun-if-changed={}", package.join("src").display());
    println!("cargo::rerun-if-changed={}", schema.display());
    println!("cargo::rerun-if-changed={}", schema.join("../config").display());
    println!("cargo::rerun-if-env-changed=GENERATOR_TOOL");
    println!("cargo::rerun-if-changed={tool}");
    println!("cargo::rustc-env=VALUE={}", helper::VALUE);
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::create_dir_all(out.join("gen")).unwrap();
    let data = std::fs::read_to_string(schema.join("value")).unwrap()
        + &std::fs::read_to_string(tool).unwrap();
    std::fs::write(out.join("gen/text"), data).unwrap();
}
"#;
    let p = fixture(root, script);
    p.change_file("schema/value", schema);
    p.change_file("config", "v1");
    p.change_file(
        "helper/Cargo.toml",
        "[package]\nname='helper'\nversion='1.0.0'\nedition='2021'",
    );
    p.change_file(
        "helper/src/lib.rs",
        &format!("pub const VALUE: &str = {implementation:?};"),
    );
    p.change_file(
        "generator/Cargo.toml",
        &format!(
            "{}\n[build-dependencies]\nhelper={{path='../helper'}}",
            p.read_file("generator/Cargo.toml")
        ),
    );
    p
}

#[cfg(unix)]
fn generate(p: &Project, inputs: &str) -> Execs {
    let mut cmd = p.cargo("build -v -Zbuild-cache");
    cmd.arg(format!("-Zbuild-cache-script=other,generator:{inputs}"))
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env("GENERATOR_TOOL", paths::root().join("tool"))
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        );
    cmd
}

#[cfg(unix)]
#[cargo_test]
fn generator_inputs_relocate() {
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    let inputs = format!("schema:config:{}", tool.display());
    let seed = generator("seed", "schema", "a");
    build(&seed)
        .with_stderr_contains(RUN)
        .with_stderr_does_not_contain(RECORDED)
        .env("GENERATOR_TOOL", &tool)
        .arg("--target-dir")
        .arg("ordinary")
        .run();
    generate(&seed, &inputs)
        .with_stderr_contains(RECORDED)
        .run();
    let p = generator("new location", "schema", "a");
    generate(&p, &inputs)
        .with_stderr_does_not_contain(RUN)
        .run();
    p.process(p.bin("app"))
        .with_stdout_data("a schema1\n")
        .run();
    let stdout = p.read_file(run_files(&p).output.join("stdout"));
    assert!(stdout.contains("cargo::rerun-if-changed=../schema\n"));
    assert!(stdout.contains("cargo::rerun-if-changed=../config\n"));
    assert!(!stdout.contains(seed.root().to_str().unwrap()));
    generate(&p, &inputs)
        .with_stderr_does_not_contain(RUN)
        .run();
    p.change_file("schema/value", "edited");
    generate(&p, &inputs).with_stderr_contains(RUN).run();
    p.process(p.bin("app"))
        .with_stdout_data("a edited1\n")
        .run();

    let check_miss = |p: Project, value: &'static str| {
        generate(&p, &inputs).with_stderr_contains(RUN).run();
        p.process(p.bin("app")).with_stdout_data(value).run();
    };
    check_miss(generator("changed", "other", "a"), "a other1\n");
    check_miss(generator("dependency", "schema", "b"), "b schema1\n");
    std::fs::write(&tool, "2").unwrap();
    check_miss(generator("external", "schema", "a"), "a schema2\n");
}

#[cfg(unix)]
#[cargo_test]
fn generator_inputs_are_bounded() {
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    let inputs = format!("schema:config:{}", tool.display());
    let linked = generator("linked", "schema", "a");
    std::os::unix::fs::symlink(&tool, linked.root().join("schema/link")).unwrap();
    generate(&linked, &inputs)
        .with_stderr_contains(RUN)
        .with_stderr_does_not_contain(RECORDED)
        .run();
    let escaped = generator("traversal", "schema", "a");
    escaped.change_file(
        "generator/build.rs",
        &escaped
            .read_file("generator/build.rs")
            .replace("../config", "../../traversal/config"),
    );
    generate(&escaped, &inputs)
        .with_stderr_contains(RUN)
        .with_stderr_does_not_contain(RECORDED)
        .run();

    for (root, inputs) in [
        ("escape", "schema:config:../tool"),
        ("missing-tool", "schema:config"),
        ("missing-config", &format!("schema:{}", tool.display())),
    ] {
        generate(&generator(root, "schema", "a"), inputs)
            .with_stderr_contains(RUN)
            .with_stderr_does_not_contain(RECORDED)
            .run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn pinned_generator_tracks_linked_sources() {
    const GENERATOR_RUN: &str = "[RUNNING] [..]/generator/[..]/out/build_script_build[..]";
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    let inputs = format!("schema:config:{}", tool.display());
    let make = |root, implementation| {
        let p = generator(root, "schema", implementation);
        p.change_file(
            "helper/build.rs",
            r#"
                fn main() {
                    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                    let suffix = std::env::var("HELPER_SUFFIX").unwrap_or_default();
                    println!("cargo::rerun-if-env-changed=HELPER_SUFFIX");
                    std::fs::write(out.join("suffix"), suffix).unwrap();
                }
            "#,
        );
        p.change_file(
            "helper/src/lib.rs",
            &format!(
                r#"
                pub const VALUE: &str = concat!({implementation:?}, include_str!(concat!(env!("OUT_DIR"), "/suffix")));
                pub const ROOT: &str = env!("CARGO_MANIFEST_DIR");
                "#
            ),
        );
        p.change_file(
            "generator/build.rs",
            &p.read_file("generator/build.rs").replace(
                "let schema = package.parent()",
                "let schema = std::path::Path::new(helper::ROOT).parent()",
            ),
        );
        p
    };
    let pinned = |p: &Project, toolchain: &str| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        let pin = blake3::hash(toolchain.as_bytes());
        cmd.arg(format!("-Zbuild-cache-script=generator@{pin}:{inputs}"))
            .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
            .env("GENERATOR_TOOL", &tool)
            .env_remove("HELPER_SUFFIX")
            .env(
                "CARGO_LOG",
                "cargo::shared_storage::build_cache::script=trace",
            );
        cmd
    };
    pinned(&make("seed", "a"), "first")
        .with_stderr_contains(RECORDED)
        .run();
    let relocated = make("different length", "a");
    pinned(&relocated, "first")
        .with_stderr_does_not_contain(GENERATOR_RUN)
        .run();
    relocated
        .process(relocated.bin("app"))
        .with_stdout_data("a schema1\n")
        .run();
    pinned(&make("new-dependency", "b"), "first")
        .with_stderr_contains(GENERATOR_RUN)
        .run();
    let changed = make("generated-dependency", "a");
    pinned(&changed, "first")
        .env("HELPER_SUFFIX", "-generated")
        .with_stderr_contains(GENERATOR_RUN)
        .run();
    changed
        .process(changed.bin("app"))
        .with_stdout_data("a-generated schema1\n")
        .run();
    pinned(&make("new-toolchain", "a"), "second")
        .with_stderr_contains(GENERATOR_RUN)
        .run();
    generate(&make("unpinned", "a"), &inputs)
        .with_stderr_contains(GENERATOR_RUN)
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn preflight_skips_only_verified_generator_prerequisites() {
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    let run = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache -Zfine-grain-locking");
        let pin = blake3::hash(b"toolchain");
        cmd.arg(format!(
            "-Zbuild-cache-script=generator@{pin}:schema:config:{}",
            tool.display()
        ))
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script", "fine-grain-locking"])
        .env("GENERATOR_TOOL", &tool)
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        );
        cmd
    };
    const HELPER: &str = "[RUNNING] [..]rustc --crate-name helper [..]";
    const COMPILER: &str = "[RUNNING] [..]rustc --crate-name build_script_build [..]";
    let seed = generator("seed", "schema", "a");
    run(&seed).with_stderr_contains(RECORDED).run();
    run(&seed)
        .with_stderr_does_not_contain("[..]Retrying [..]")
        .with_stderr_does_not_contain(RUN)
        .run();
    let p = generator("other path", "schema", "a");
    for _ in 0..2 {
        run(&p)
            .with_stderr_does_not_contain(HELPER)
            .with_stderr_does_not_contain(COMPILER)
            .with_stderr_does_not_contain(RUN)
            .run();
        let dep_info = p.read_file("target/debug/app.d");
        for path in [
            "generator/build.rs",
            "helper/src/lib.rs",
            "schema/value",
            "config",
        ] {
            assert!(dep_info.contains(path), "{path} missing from {dep_info}");
        }
        p.process(p.bin("app"))
            .with_stdout_data("a schema1\n")
            .run();
    }
    for (root, schema, implementation) in
        [("schema-edit", "new", "a"), ("source-edit", "schema", "b")]
    {
        run(&generator(root, schema, implementation))
            .with_stderr_contains("[COMPILING] helper [..]")
            .with_stderr_contains(RUN)
            .run();
    }
    // Lose an object after publishing the candidate. Replan with the
    // executable edge before trying to run the script.
    let hash = blake3::hash(b"schema1").to_hex().to_string();
    std::fs::remove_file(
        paths::cargo_home()
            .join("storage/v2/objects")
            .join(&hash[..2])
            .join(&hash[2..]),
    )
    .unwrap();
    let missing = generator("missing-object", "schema", "a");
    run(&missing)
        .with_stderr_contains("[..]Retrying [..]changed cached generator evidence[..]")
        .with_stderr_contains(RUN)
        .run();
    missing
        .process(missing.bin("app"))
        .with_stdout_data("a schema1\n")
        .run();

    std::fs::write(&tool, "2").unwrap();
    run(&generator("tool-edit", "schema", "a"))
        .with_stderr_contains(RUN)
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn closed_generator_skips_private_scripts_but_preserves_shared_roots() {
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    let run = |root, shared: bool, jobs: u8| {
        let p = generator(root, "schema", "a");
        p.change_file(
            "helper/build.rs",
            r#"fn main() { println!("cargo::rustc-cfg=from_helper"); }"#,
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        let pin = blake3::hash(b"pure-closure");
        cmd.arg(format!(
            "-Zbuild-cache-script=generator@closure-{pin}:schema:config:{}",
            tool.display()
        ))
        .arg(format!("-j{jobs}"))
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env("GENERATOR_TOOL", &tool)
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        );
        if shared {
            cmd.arg("--workspace");
        }
        cmd
    };
    const GENERATOR_RUN: &str = "[RUNNING] [..]/generator/[..]/out/build_script_build[..]";
    run("seed", false, 1).with_stderr_contains(RECORDED).run();
    run("other", false, 3)
        .with_stderr_does_not_contain(RUN)
        .with_stderr_does_not_contain("[COMPILING] helper [..]")
        .run();
    run("workspace-seed", true, 2).run();
    run("shared", true, 2)
        .with_stderr_contains("[COMPILING] helper [..]")
        .with_stderr_does_not_contain(GENERATOR_RUN)
        .run();
}

#[cfg(unix)]
#[cargo_test]
fn generator_pruning_preserves_compiler_warnings() {
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    for root in ["producer", "consumer"] {
        let p = generator(root, "schema", "a");
        let source = p
            .read_file("generator/build.rs")
            .replace("fn main() {", "fn main() { let unused_marker = 42;");
        p.change_file("generator/build.rs", &source);
        let pin = blake3::hash(b"toolchain");
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.arg(format!(
            "-Zbuild-cache-script=generator@{pin}:schema:config:{}",
            tool.display()
        ))
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env("GENERATOR_TOOL", &tool)
        .with_stderr_contains("[..]unused variable: `unused_marker`[..]")
        .run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn pruned_build_script_replays_unused_dependencies() {
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    for root in ["seed", "reuse"] {
        let p = generator(root, "schema", "a");
        p.change_file(
            "generator/build.rs",
            &p.read_file("generator/build.rs")
                .replace("helper::VALUE", "\"a\""),
        );
        p.change_file(
            "generator/Cargo.toml",
            &(p.read_file("generator/Cargo.toml")
                + "\n[lints.cargo]\nunused_dependencies='warn'\n"),
        );
        let pin = blake3::hash(b"toolchain");
        let mut cmd = p.cargo("build --all-targets -p generator -v -Zbuild-cache");
        cmd.arg(format!(
            "-Zbuild-cache-script=generator@{pin}:schema:config:{}",
            tool.display()
        ))
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env("GENERATOR_TOOL", &tool)
        .with_stderr_contains("[WARNING] unused dependency `helper`");
        if root == "reuse" {
            cmd.with_stderr_does_not_contain("[COMPILING] helper [..]");
        }
        cmd.run();
    }
}

#[cfg(unix)]
#[cargo_test]
fn implementation_pin_keeps_registry_dependency_scripts() {
    cargo_test_support::registry::Package::new("registry_helper", "1.0.0")
        .file("src/lib.rs", "pub fn library() {}")
        .file("build.rs", "fn main() {}")
        .publish();
    let tool = paths::root().join("tool");
    std::fs::write(&tool, "1").unwrap();
    for root in ["seed", "reuse"] {
        let p = generator(root, "schema", "a");
        p.change_file(
            "generator/Cargo.toml",
            &(p.read_file("generator/Cargo.toml") + "\nregistry_helper='=1.0.0'\n"),
        );
        let pin = blake3::hash(b"toolchain");
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.arg(format!(
            "-Zbuild-cache-script=generator@{pin}:schema:config:{}",
            tool.display()
        ))
        .masquerade_as_nightly_cargo(&["build-cache", "build-cache-script"])
        .env(
            "CARGO_LOG",
            "cargo::shared_storage::build_cache::script=trace",
        )
        .env("GENERATOR_TOOL", &tool)
        .with_stderr_contains("[RUNNING] [..]/registry_helper/[..]/out/build_script_build[..]")
        .with_stderr_does_not_contain("[..]verified generator plan[..]");
        if root == "seed" {
            cmd.with_stderr_contains(RECORDED);
        }
        cmd.run();
    }
}
