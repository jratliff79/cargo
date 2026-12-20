use super::*;
use cargo_test_support::paths::{self, CargoPathExt};

#[cargo_test]
fn storage_directory_after_local_eviction() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("LIB_INPUT") }"#,
        )
        .publish();
    let shared = paths::root().join("shared");
    let build = |p: &Project| {
        let mut command = p.cargo("build -v -Zbuild-cache");
        command
            .masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_STORAGE_DIR", &shared)
            .env("LIB_INPUT", "first")
            .arg("--config")
            .arg("storage.prefetch-timeout-ms=5000")
            .arg("--config")
            .arg(r#"profile.dev.trim-paths="all""#);
        command
    };
    let local = paths::cargo_home().join("storage");
    build(&app("seed"))
        .arg("--config")
        .arg("storage.build-cache-wait=15")
        .env("CARGO_LOG", "cargo::shared_storage=trace")
        .with_stderr_contains("[..]build cache executing key=[..]")
        .with_stderr_contains("[..]storage publication queued key=[..]")
        .with_stderr_contains("[..]storage publication acknowledged key=[..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert!(shared.join("cargo/v1/index").is_dir());
    let consumer = app("consumer");
    let gc = || {
        let mut cmd = consumer.cargo("clean gc -Zgc -Zshared-object-storage");
        cmd.masquerade_as_nightly_cargo(&["gc", "shared-object-storage"]);
        cmd
    };
    gc().arg("--max-shared-storage-size=0")
        .arg("--dry-run")
        .run();
    gc().arg("--storage-report")
        .with_stdout_contains(r#"[..]"named_roots":1,[..]"#)
        .run();
    gc().arg("--max-shared-storage-size=0").run();
    gc().arg("--storage-report")
        .with_stdout_contains(r#"[..]"named_roots":0,[..]"content_bytes":0[..]"#)
        .run();
    // The provider must still supply the dependency after local collection.
    build(&consumer)
        .arg("--offline")
        .env("CARGO_LOG", "cargo::shared_storage=trace")
        .with_stderr_contains("[..]storage flush[..]index_reads: 1, index_writes: 0, blob_reads: [..]blob_writes: 0, [..]io_time: [..]")
        .with_stderr_contains("[..]storage lookup started key=[..]")
        .with_stderr_contains("[..]storage index imported key=[..]")
        .with_stderr_contains("[..]build cache installed key=[..]")
        .with_stderr_contains("[..]build cache input hashed bytes=[..] elapsed=[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("first\n")
        .run();
    build(&consumer)
        .env("CARGO_LOG", "cargo::shared_storage=debug")
        .with_stderr_contains("[..]storage flush[..]index_reads: 0, index_writes: 0, blob_reads: 0, blob_writes: 0[..]")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();

    // A different environment observation must trigger a real compilation.
    build(&app("changed"))
        .env("LIB_INPUT", "second")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    local.rm_rf();
    build(&app("again"))
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();

    local.rm_rf();
    shared.join("cargo/v1/objects").rm_rf();
    // The next build loses the local outbox and must recover the repair
    // from the shared directory, even on a slow filesystem.
    build(&app("missing"))
        .arg("--config")
        .arg("storage.build-cache-wait=15")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    local.rm_rf();
    build(&app("recovered"))
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn project_cannot_select_storage_directory() {
    Package::new("regdep", "0.1.0")
        .file("src/lib.rs", "pub fn value() {}")
        .publish();
    let p = app("consumer");
    let shared = paths::root().join("untrusted");
    p.change_file(
        ".cargo/config.toml",
        &format!("[storage]\ndir = {:?}\n", shared),
    );
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.dir must be configured by the user")
        .run();
    assert!(!shared.exists());

    p.change_file(".cargo/config.toml", "[storage]\nbuild-cache-wait = 30\n");
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.build-cache-wait must be configured by the user")
        .run();
    p.change_file(
        ".cargo/config.toml",
        "[storage]\nbuild-cache-host-link-id = 'project'\n",
    );
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage.build-cache-host-link-id must be configured by the user",
        )
        .run();
    p.change_file(
        ".cargo/config.toml",
        "[storage]\nbuild-cache-macro-id = 'project'\n",
    );
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.build-cache-macro-id must be configured by the user")
        .run();
    p.change_file(".cargo/config.toml", "");
    p.cargo("build -Zbuild-cache")
        .env("CARGO_STORAGE_BUILD_CACHE_MACRO_ID", " ")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.build-cache-macro-id cannot be empty")
        .run();
    p.cargo("build -Zbuild-cache --config storage.build-cache-wait=0")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.build-cache-wait must be between 1 and 300 seconds")
        .run();
}

#[cargo_test]
fn storage_summary_contains_counters_without_cache_identifiers() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { "private-input" }"#,
        )
        .publish();
    let result = app("producer")
        .cargo("build -Zbuild-cache --config storage.build-cache-wait=15")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env(
            "CARGO_STORAGE_DIR",
            paths::root().join("private-destination"),
        )
        .env("CARGO_LOG", "cargo::storage_summary=debug")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#)
        .run();
    let stderr = String::from_utf8(result.stderr).unwrap();
    let mut summaries = stderr
        .lines()
        .filter_map(|line| line.split_once("storage-summary-v1 "));
    let (_, payload) = summaries.next().unwrap();
    assert!(summaries.next().is_none());
    let summary: serde_json::Value = serde_json::from_str(payload).unwrap();
    assert_eq!(summary["writable"], true);
    assert_eq!(summary["pending"], 0);
    assert_eq!(summary["unqueued"], 0);
    assert_eq!(summary["totals"]["index_writes"], 1);
    assert!(summary["totals"]["bytes_written"].as_u64().unwrap() > 0);
    assert!(!payload.contains("private"));
    assert!(!payload.contains("regdep"));
}

#[cargo_test]
fn switching_named_providers_after_local_eviction() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("INPUT") }"#,
        )
        .publish();
    let build = |project: &Project, provider: &str, input: &str| {
        let mut cmd = project.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("INPUT", input)
            .env("CARGO_STORAGE_PROVIDER", provider)
            .env("CARGO_STORAGE_BUILD_CACHE_WAIT", "15")
            .arg("--config")
            .arg(r#"profile.dev.trim-paths="all""#);
        for name in ["first", "second"] {
            let dir = paths::root().join(name);
            cmd.arg("--config")
                .arg(format!("storage.providers.{name}.dir={dir:?}"));
        }
        cmd
    };
    for (name, input) in [("first", "alpha"), ("second", "beta")] {
        build(&app(&format!("seed-{name}")), name, input)
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
            .run();
        assert!(paths::root().join(name).join("cargo/v1/index").is_dir());
        paths::cargo_home().join("storage").rm_rf();
    }
    for (name, input) in [("first", "alpha"), ("second", "beta")] {
        let consumer = app(&format!("consumer-{name}"));
        build(&consumer, name, input)
            .arg("--offline")
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
            .run();
        consumer
            .process(consumer.bin("app"))
            .with_stdout_data(format!("{input}\n"))
            .run();
        build(&consumer, name, input)
            .arg("--frozen")
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
            .run();
        paths::cargo_home().join("storage").rm_rf();
    }
}

#[cargo_test]
fn publication_wait_requires_a_working_local_store() {
    paths::cargo_home().mkdir_p();
    let p = project().file("src/lib.rs", "").build();
    std::fs::write(paths::cargo_home().join("storage"), "unavailable").unwrap();
    let build = || {
        let mut cmd = p.cargo("build -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"]);
        cmd
    };
    build()
        .with_stderr_contains("[WARNING] disabling shared cache[..]")
        .run();
    build()
        .env("CARGO_STORAGE_DIR", paths::root().join("destination"))
        .arg("--config")
        .arg("storage.build-cache-wait=5")
        .with_status(101)
        .with_stderr_contains("[ERROR] build cache unavailable for publication")
        .run();
    p.change_file(".cargo/config.toml", "[storage]\nbuild-cache-wait = 5\n");
    build()
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.build-cache-wait must be configured by the user")
        .run();
}

#[cargo_test]
fn publication_wait_cannot_come_from_source_project_or_alias() {
    let p = project().file("src/lib.rs", "").build();
    p.change_file(".cargo/config.toml", "[storage]\nbuild-cache-wait = 5\n");
    p.cargo("fetch -Zsource-cache")
        .masquerade_as_nightly_cargo(&["source-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.build-cache-wait must be configured by the user")
        .run();
    p.change_file(
        ".cargo/config.toml",
        "[alias]\nwait = 'build --config storage.build-cache-wait=5'\n",
    );
    p.cargo("-Zbuild-cache wait")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] cannot select storage through `--config` in command alias `wait`",
        )
        .run();
}
