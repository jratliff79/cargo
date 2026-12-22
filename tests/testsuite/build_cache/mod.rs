//! Reuse across private build directories.

mod coverage;
mod directory;
#[cfg(unix)]
mod ipc;
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
mod macros;
#[cfg(unix)]
mod native;
mod outside;
#[cfg(unix)]
mod provider;
mod scripts;

use crate::prelude::*;
use crate::utils::tools;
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

/// Clippy runs as a workspace wrapper.
#[cargo_test]
fn workspace_wrapper_only_excludes_members() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let check = |dir: &str| {
        let mut cmd = app(dir).cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    check("seed").run();
    check("wrapped")
        .env("RUSTC_WORKSPACE_WRAPPER", tools::echo_wrapper())
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("WRAPPER CALLED: rustc --crate-name app [..]")
        .with_stderr_contains("[..]reason=Wrapper package=app[..]")
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    // A general wrapper also sees dependencies.
    check("general")
        .env("RUSTC_WRAPPER", tools::echo_wrapper())
        .with_stderr_contains("WRAPPER CALLED: rustc --crate-name regdep [..]")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=0[..]")
        .run();
}

#[cargo_test]
fn sharing_policy_is_reversible_and_preserves_freshness() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    build(&app("seed")).run();
    let local = app("local");
    let manifest = local.read_file("Cargo.toml");
    local.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.regdep]\nshare = false\n"),
    );
    build(&local)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[..]reason=SharingPolicy[..]")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=0[..]")
        .run();
    build(&local)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    build(&app("restored"))
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
}

#[cargo_test]
fn sharing_policy_diagnostics() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let p = app("policy");
    let manifest = p.read_file("Cargo.toml");
    p.change_file(
        "Cargo.toml",
        &format!("{manifest}\n[workspace.build-cache.package.regdeb]\nshare = false\n"),
    );
    p.cargo("check -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_stderr_contains(
            "[WARNING] `workspace.build-cache.package.regdeb` did not match any packages",
        )
        .with_stderr_contains("[HELP] a package with a similar name exists: `regdep`")
        .run();
    p.cargo("check")
        .with_stderr_contains("[WARNING] ignoring `workspace.build-cache`")
        .with_stderr_contains("  [..]= [HELP] pass `-Zbuild-cache` to enable it")
        .run();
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
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    build("first")
        .with_stderr_contains("[..]build cache summary compiler_hits=0 compiler_misses=1[..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[..]build cache miss[..]")
        .with_stderr_contains("[..]build cache bypass[..]reason=ExecutableLinkInputs[..]")
        .run();
    build("some space")
        .with_stderr_contains("[..]build cache summary compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    build("empty")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .env("LIB_INPUT", "")
        .with_stderr_contains("[..]build cache miss[..]")
        .run();
}

#[cargo_test]
fn private_directories_and_fresh_rebuild() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", r#"pub fn value() -> u32 { 42 }"#)
        .publish();
    let seed = app("seed");
    let consumer = app("private build");
    let build = |p: &Project| {
        let mut command =
            p.cargo("build -v -Zbuild-cache -Zfine-grain-locking -Zshared-object-storage");
        command
            .masquerade_as_nightly_cargo(&[
                "build-cache",
                "fine-grain-locking",
                "shared-object-storage",
            ])
            .env("CARGO_BUILD_BUILD_DIR", p.root().join("intermediate"))
            .arg("--config")
            .arg(r#"profile.dev.trim-paths="all""#);
        command
    };
    build(&seed)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&consumer)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("42\n")
        .run();
    build(&consumer)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
}

#[cargo_test]
fn corrupt_metadata_falls_back_before_installation() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 7 }")
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache", "build-analysis"])
            .args(&["-Zbuild-analysis", "--config", "storage.history=true"]);
        cmd
    };
    let seed = app("seed");
    build(&seed).run();
    let metadata = seed
        .glob("target/debug/build/regdep/*/out/*.rmeta")
        .next()
        .unwrap()
        .unwrap();
    let digest = blake3::hash(&std::fs::read(metadata).unwrap()).to_hex();
    let path = cargo_test_support::paths::home()
        .join(".cargo/storage/v2/objects")
        .join(&digest[..2])
        .join(&digest[2..]);
    assert!(path.is_file());
    std::fs::write(&path, "damaged").unwrap();
    let second = app("second");
    build(&second)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    second
        .process(second.bin("app"))
        .with_stdout_data("7\n")
        .run();
    build(&app("third"))
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    let output = second
        .cargo("report cache -Zbuild-analysis --health --all-projects --format json")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .run();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["health"]["object_corruptions"].as_u64().unwrap() > 0);
    assert_eq!(report["health"]["object_repairs"], 1);
    assert_eq!(report["totals"]["installed"], 1);
}

#[cargo_test]
fn failed_local_publication_does_not_seed_the_cache() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("LIB_INPUT") }"#,
        )
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("LIB_INPUT", "new");
        cmd
    };
    let seed = app("seed");
    build(&seed).env("LIB_INPUT", "old").run();
    let marker = seed
        .glob("target/debug/build/regdep/*/fingerprint/lib-regdep")
        .next()
        .unwrap()
        .unwrap();
    let details = marker.with_extension("json");
    std::fs::remove_file(&details).unwrap();
    std::fs::create_dir(&details).unwrap();
    build(&seed)
        .with_status(101)
        .with_stderr_contains("[ERROR] failed to write [..]lib-regdep.json[..]")
        .run();
    assert!(std::fs::read(&marker).unwrap().is_empty());
    std::fs::remove_dir(details).unwrap();
    build(&app("other"))
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&seed)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert!(!std::fs::read(&marker).unwrap().is_empty());
}

#[cargo_test]
fn obstructed_dep_info_prevents_installation() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 9 }")
        .publish();
    let build = |p: &Project| {
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    let seed = app("seed");
    build(&seed).run();
    let consumer = app("consumer");
    let dep = seed
        .glob("target/debug/build/regdep/*/fingerprint/dep-lib-regdep")
        .next()
        .unwrap()
        .unwrap();
    let dep = consumer.root().join(dep.strip_prefix(seed.root()).unwrap());
    std::fs::create_dir_all(&dep).unwrap();
    build(&consumer)
        .with_status(101)
        .with_stderr_contains("[ERROR] invalid dep-info destination[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert!(!dep.with_file_name("lib-regdep").exists());
    assert_eq!(
        consumer
            .glob("target/debug/build/regdep/*/out/*.rlib")
            .count(),
        0
    );
    std::fs::remove_dir(dep).unwrap();
    build(&consumer)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("9\n")
        .run();
}

#[cargo_test]
fn cfg_rustflags_preserve_order_and_spelling() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> u32 { if cfg!(linker = "one") { 1 } else { 2 } }"#,
        )
        .publish();
    let build = |dir: &str, flags: &str| {
        let p = app(dir);
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("RUSTFLAGS", flags)
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    let flags = r#"--cfg=custom --cfg linker="one""#;
    build("seed", flags)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    build("reuse", flags)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build("reordered", r#"--cfg linker="one" --cfg=custom"#)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    build("joined", r#"--cfg=custom --cfg=linker="one""#)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    build("changed", r#"--cfg=custom --cfg linker="two""#)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
}

#[cargo_test]
fn linker_selection_in_library_checks() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 5 }")
        .publish();
    // No native link occurs, so these tools need not be installed.
    let check = |dir: &str, flags: &str| {
        let mut cmd = app(dir).cargo("check -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("RUSTFLAGS", flags)
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace");
        cmd
    };
    let flags = "--cfg custom -C link-arg=-fuse-ld=mold";
    check("seed", flags)
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    check("reuse", flags)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    check("changed", "--cfg custom -C link-arg=-fuse-ld=lld")
        .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
        .run();
    check(
        "repeated",
        "--cfg custom -C link-arg=-fuse-ld=mold -Clink-arg=-fuse-ld=mold",
    )
    .with_stderr_contains("[..]compiler_hits=0 compiler_misses=1[..]")
    .run();
    check("conflicting", flags)
        .masquerade_as_nightly_cargo(&["build-cache", "profile-rustflags"])
        .arg("-Zprofile-rustflags")
        .arg(r#"--config=profile.dev.rustflags=["-Clink-arg=-fuse-ld=lld"]"#)
        .with_stderr_contains("[..]reason=CompilerOptions[..]")
        .run();
    check("original", flags)
        .with_stderr_contains("[..]compiler_hits=1 compiler_misses=0[..]")
        .run();
    check("other", "-Clink-arg=-fuse-ld=gold")
        .with_stderr_contains("[..]reason=CompilerOptions[..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn disabled_or_unsupported_commands_run_normally() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 5 }")
        .publish();
    app("seed")
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .run();
    app("disabled")
        .cargo("build -v")
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_does_not_contain("[..]build cache input hashed[..]")
        .run();
    app("custom")
        .cargo("build -v -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("RUSTFLAGS", "--cfg=custom -Copt-level=1")
        .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_does_not_contain("[..]build cache input hashed[..]")
        .run();
}

#[cargo_test]
fn external_reads_are_not_shared() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { include_str!(env!("EXTERNAL_INPUT")) }"#,
        )
        .publish();
    let input = cargo_test_support::paths::root().join("external input.txt");
    for name in ["one", "two"] {
        let p = app(name);
        std::fs::write(&input, name).unwrap();
        p.cargo("build -v -Zbuild-cache")
            .masquerade_as_nightly_cargo(&["build-cache"])
            .env("EXTERNAL_INPUT", &input)
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
            .run();
        p.process(p.bin("app"))
            .with_stdout_data(&format!("{name}\n"))
            .run();
    }
}

#[cargo_test]
fn cache_report_distinguishes_local_freshness_from_installed_results() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() -> u32 { 42 }")
        .publish();
    let run = |dir: &str, expected: &str| {
        let output = app(dir)
            .cargo("build -Zbuild-cache")
            .masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_LOG", "cargo::build_cache_report=debug")
            .env("PRIVATE_VALUE", "private-value")
            .run();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let records = |prefix: &str| {
            stderr
                .lines()
                .filter_map(|line| {
                    let (_, json) = line.split_once(prefix)?;
                    assert!(!json.contains("private-value"));
                    assert!(!json.contains(dir));
                    Some(serde_json::from_str::<serde_json::Value>(json).unwrap())
                })
                .collect::<Vec<_>>()
        };
        let units = records("build-cache-unit-v1 ");
        assert_eq!(units.len(), 2, "{stderr}");
        assert_eq!(units[0]["identity"]["package"], "regdep");
        assert_eq!(units[0]["decision"]["outcome"], expected);
        assert_eq!(units[0]["success"], true);
        let timings = &units[0]["timings"];
        assert!(timings["request_us"].is_number());
        if expected == "installed" {
            for field in ["cpu_user_us", "cpu_system_us", "peak_rss"] {
                assert!(units[0].get(field).unwrap().is_null());
            }
            assert_eq!(timings["command_us"], 0);
            assert_eq!(timings["record_us"], 0);
            assert!(timings["restore_us"].as_u64().unwrap() > 0);
        } else {
            #[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
            for field in ["cpu_user_us", "cpu_system_us", "peak_rss"] {
                assert!(units[0][field].is_u64(), "{stderr}");
            }
            assert_eq!(units[0]["publication"], "local");
            assert_eq!(units[0]["decision"]["reason"], "empty-index");
            assert!(timings["command_us"].as_u64().unwrap() > 0);
        }
        let totals = records("build-cache-summary-v1 ");
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0][expected]["jobs"], 1);
        assert_eq!(totals[0][expected]["job_us"], units[0]["job_us"]);
        assert_eq!(units[1]["decision"]["reason"], "executable-link-inputs");
    };
    run("private-producer", "miss");
    run("private-consumer", "installed");
    let output = app("private-warm");
    output
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::storage_summary=debug")
        .with_stderr_does_not_contain("[..]build-cache-unit-v1 [..]")
        .run();
    output
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_stderr_contains(r#"[..]build-cache-summary-v1 [..]"fresh":[..]"jobs":2[..]"#)
        .run();
}

#[cargo_test]
fn cache_history_is_explicit_and_omits_private_build_inputs() {
    let p = project()
        .at("sensitive-directory")
        .file("src/main.rs", "fn main(){panic!()}")
        .build();
    let dir = cargo_test_support::paths::log_dir().join("cache");
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .run();
    assert!(!dir.exists());
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&["--config", "storage.history=true"])
        .env("RUSTFLAGS", "--cfg private_command_flag")
        .env("SECRET", "private_environment_value")
        .run();
    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(files.len(), 1);
    let path = files[0].as_ref().unwrap().path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    let run = std::fs::read_to_string(path).unwrap();
    for secret in [
        "sensitive-directory",
        "private_command_flag",
        "private_environment_value",
    ] {
        assert!(!run.contains(secret));
    }
    let events = run
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(events[0]["schema"], 1);
    assert_eq!(events.last().unwrap()["event"], "end");
    assert_eq!(events.last().unwrap()["success"], true);
    assert!(events.iter().any(|event| event["event"] == "unit"));
}

#[cargo_test]
fn project_configuration_cannot_enable_cache_history() {
    let p = project()
        .file("src/lib.rs", "")
        .file(".cargo/config.toml", "[storage]\nhistory=true")
        .build();
    p.cargo("check -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.history must be configured by the user")
        .run();
    assert!(!cargo_test_support::paths::log_dir().join("cache").exists());
}

#[cfg(not(any(target_os = "solaris", target_os = "illumos")))]
#[cargo_test]
fn cache_report_measures_failed_build_script() {
    let p = project()
        .file("src/lib.rs", "")
        .file("build.rs", "fn main() { std::process::exit(1); }")
        .build();
    let output = p
        .cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_LOG", "cargo::build_cache_report=debug")
        .with_status(101)
        .with_stderr_contains("[ERROR] failed to run custom build command for [..]")
        .run();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let script = stderr
        .lines()
        .filter_map(|line| line.split_once("build-cache-unit-v1 "))
        .map(|(_, json)| serde_json::from_str::<serde_json::Value>(json).unwrap())
        .find(|unit| unit["identity"]["mode"] == "run-custom-build")
        .unwrap();
    assert_eq!(script["success"], false);
    assert!(script["cpu_user_us"].is_u64());
    assert!(script["cpu_system_us"].is_u64());
}

#[cargo_test]
fn cache_history_times_documentation_commands() {
    let p = project().file("src/lib.rs", "").build();
    p.cargo("doc -Zbuild-analysis")
        .masquerade_as_nightly_cargo(&["build-analysis"])
        .args(&["--config", "storage.history=true"])
        .run();
    let path = std::fs::read_dir(cargo_test_support::paths::log_dir().join("cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let unit = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["mode"] == "doc")
        .unwrap();
    assert!(unit["command_us"].as_u64().unwrap() > 0);
    assert_eq!(unit["decision"]["outcome"], "bypass");
}

#[cargo_test]
fn generated_registry_sources_require_exact_pin() {
    const RUSTC: &str = "[RUNNING] [..]rustc --crate-name regdep [..]";
    Package::new("regdep", "0.1.0")
        .file("build.rs", r#"fn main() {
            std::fs::write(std::path::Path::new(&std::env::var_os("OUT_DIR").unwrap()).join("value"),"42").unwrap();
        }"#)
        .file("src/lib.rs", r#"pub fn value() -> u32 { include!(concat!(env!("OUT_DIR"), "/value")) }"#)
        .publish();
    let run = |root, pin: &str| {
        let p = app(root);
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_PROFILE_DEV_TRIM_PATHS", "all")
            .env("CARGO_LOG", "cargo::shared_storage::build_cache=trace")
            .env("CARGO_STORAGE_BUILD_CACHE_GENERATED", pin);
        cmd
    };
    let result = run("probe", "regdep").with_stderr_contains(RUSTC).run();
    let log = String::from_utf8(result.stderr).unwrap();
    let pin = log
        .lines()
        .find_map(|line| line.split_once("generated source pin pin=regdep@"))
        .unwrap()
        .1;
    let policy = format!("regdep@{}", &pin[..64]);
    run("first", &policy).with_stderr_contains(RUSTC).run();
    run("restored", &policy)
        .with_stderr_does_not_contain(RUSTC)
        .run();
    run("different", &format!("regdep@{}", "0".repeat(64)))
        .with_stderr_contains(RUSTC)
        .run();
    run("name-only", "regdep").with_stderr_contains(RUSTC).run();
}
