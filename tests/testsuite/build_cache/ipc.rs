use std::path::Path;
use std::time::{Duration, Instant};

use cargo_test_support::Execs;
use cargo_test_support::paths::{self, CargoPathExt};

use super::provider::{Fault, Server};
use super::*;

fn library() {
    Package::new("regdep", "0.1.0")
        .file(
            "src/lib.rs",
            r#"pub fn value() -> &'static str { env!("LIB_INPUT") }"#,
        )
        .publish();
}

fn build(p: &Project, endpoint: &Path) -> Execs {
    let mut cmd = p.cargo("build -v -Zbuild-cache");
    cmd.masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_ENDPOINT", endpoint)
        .env("LIB_INPUT", "alpha")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#);
    cmd
}

fn evict() {
    paths::cargo_home().join("storage").rm_rf();
}

#[cargo_test]
fn reuse_after_provider_restart() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let first = app("first");
    first
        .cargo("build")
        .env("LIB_INPUT", "alpha")
        .env("CARGO_STORAGE_ENDPOINT", &socket)
        .run();
    assert_eq!(server.count("GetCapabilities"), 0);
    server.fault(Fault::Conflict);
    build(&app("seed"), &socket)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert_eq!(server.count("PutIf"), 2);
    assert!(server.count("Put") >= 2);
    let index = server
        .keys()
        .into_iter()
        .find(|key| key.starts_with("index/"))
        .unwrap();
    drop(server);
    evict();

    let server = Server::start(&socket, &repo);
    server.fault(Fault::Disconnect);
    let consumer = app("consumer");
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name app [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    // The HTTP client may transparently reconnect on an idle socket.
    // The retried request must carry the same repository identity.
    assert!(server.count("GetCapabilities") >= 1);
    assert!(server.count("Get") >= 5);
    assert_eq!(server.count("PutIf"), 0);
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();

    // The new environment produces a distinct candidate. Lose the response
    // to its successful update and require an index reread.
    server.fault(Fault::LostReply);
    let changed = app("changed");
    let reads = server.count("Get");
    build(&changed, &socket)
        .env("LIB_INPUT", "beta")
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    changed
        .process(changed.bin("app"))
        .with_stdout_data("beta\n")
        .run();
    assert!(server.count("Get") >= reads + 3);
    let root: serde_json::Value = serde_json::from_slice(&server.read(&index)).unwrap();
    assert_eq!(root["candidates"].as_array().unwrap().len(), 2);

    evict();
    server.fault(Fault::ReadOnly);
    let writes = server.count("PutIf");
    let puts = server.count("Put");
    build(&app("reader"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&app("writer"), &socket)
        .env("LIB_INPUT", "gamma")
        .env(
            "CARGO_LOG",
            "cargo::build_cache_report=debug,cargo::storage_summary=debug",
        )
        .with_stderr_contains(r#"[..]"publication":"queue-error"[..]"#)
        .with_stderr_contains(r#"[..]"unqueued":1[..]"#)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert_eq!(server.count("PutIf"), writes);
    assert_eq!(server.count("Put"), puts);
}

#[cargo_test]
fn transient_upload_failure_recovers_in_one_command() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.fault(Fault::BusyOnce);
    build(&app("producer"), &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .run();
    assert!(server.count("Put") >= 2);
    assert_eq!(server.count("PutIf"), 1);
    evict();
    build(&app("fresh"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn unavailable_conditional_writes_preserve_the_transport_retry_limit() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("shared"));
    server.fault(Fault::RejectIndexes);
    build(&app("producer"), &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage publication incomplete [..]")
        .run();
    assert_eq!(server.count("PutIf"), 3);
}

#[cargo_test]
fn standalone_flush_replays_without_loading_a_project() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let producer = app("producer");
    let server = Server::start(&socket, &repo);
    server.fault(Fault::RejectWrites);
    build(&producer, &socket).run();
    assert_eq!(server.count("PutIf"), 0);
    drop(server);
    let server = Server::start(&socket, &repo);
    let flush = || {
        let mut cmd = producer.cargo("clean gc -Zgc -Zshared-object-storage --storage-flush");
        cmd.masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
            .cwd(paths::root())
            .env("CARGO_STORAGE_ENDPOINT", &socket);
        cmd
    };
    flush()
        .arg("--offline")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage publication requires an enabled storage destination")
        .run();
    flush()
        .arg("--dry-run")
        .with_status(101)
        .with_stderr_contains("[ERROR] `--storage-flush` cannot be combined with `--dry-run`")
        .run();
    assert_eq!(server.count("GetCapabilities"), 0);
    flush().run();
    assert_eq!(server.count("PutIf"), 1);
    flush().run();
    assert_eq!(server.count("PutIf"), 1);
    evict();
    build(&app("fresh"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn requested_publication_reports_failure_and_replays_after_restart() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    server.fault(Fault::RejectWrites);
    let producer = app("producer");
    build(&producer, &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage publication incomplete [..]")
        .run();
    assert!(server.count("Put") > 0);
    assert_eq!(server.count("PutIf"), 0);
    drop(server);

    // A fresh command has no new results. Its explicit wait still
    // covers durable intents left by the previous invocation.
    let server = Server::start(&socket, &repo);
    build(&producer, &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .run();
    assert_eq!(server.count("PutIf"), 1);
    evict();
    let consumer = app("fresh");
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
}

#[cargo_test]
fn failed_transfers_fall_back_to_the_compiler() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    build(&app("seed"), &socket).run();
    assert_eq!(server.count("PutIf"), 1);
    for (name, fault) in [
        ("damaged", Fault::Corrupt),
        ("missing", Fault::Missing),
        ("malformed", Fault::Malformed),
        ("wrong-type", Fault::WrongType),
        ("oversized", Fault::Oversized),
        ("unavailable-service", Fault::Unavailable),
        ("late", Fault::Delay(Duration::from_secs(30))),
        ("incompatible", Fault::WrongService),
    ] {
        evict();
        server.fault(fault);
        let p = app(name);
        let start = Instant::now();
        build(&p, &socket)
            .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
            .run();
        assert!(start.elapsed() < Duration::from_secs(15));
        p.process(p.bin("app")).with_stdout_data("alpha\n").run();
        build(&p, &socket)
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
            .run();
    }
    drop(server);
    evict();
    build(&app("unavailable"), &socket)
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    build(&app("local"), &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn ambiguous_or_offline_endpoints_get_no_requests() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    build(&app("ambiguous"), &socket)
        .env("CARGO_STORAGE_DIR", paths::root().join("other"))
        .with_status(101)
        .with_stderr_contains("[ERROR] configure only one of storage.dir and storage.endpoint")
        .run();
    build(&app("offline"), &socket).arg("--offline").run();
    assert_eq!(server.count("GetCapabilities"), 0);
}

#[cargo_test]
fn user_can_allow_more_time_for_a_slow_service() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    build(&app("producer"), &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .run();
    evict();
    server.allow_timeout_ms(2000);
    server.fault(Fault::Delay(Duration::from_millis(350)));
    build(&app("consumer"), &socket)
        .arg("--config")
        .arg("storage.request-timeout-ms=2000")
        .env("CARGO_STORAGE_PREFETCH_TIMEOUT_MS", "5000")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
}

#[cargo_test]
fn project_cannot_extend_storage_deadlines() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    let p = app("untrusted");
    for (key, maximum) in [("request-timeout-ms", 5000), ("prefetch-timeout-ms", 10000)] {
        p.change_file(".cargo/config.toml", &format!("[storage]\n{key} = 1000\n"));
        build(&p, &socket)
            .with_status(101)
            .with_stderr_contains(&format!(
                "[ERROR] storage.{key} must be configured by the user"
            ))
            .run();
        p.change_file(".cargo/config.toml", "");
        for bad in [0, maximum + 1] {
            build(&p, &socket)
                .arg("--config")
                .arg(format!("storage.{key}={bad}"))
                .with_status(101)
                .with_stderr_contains(&format!(
                    "[ERROR] storage.{key} must be between 1 and {maximum} milliseconds"
                ))
                .run();
        }
    }
    assert_eq!(server.count("GetCapabilities"), 0);
}

#[cargo_test]
fn provider_name_and_arguments_require_user_authority() {
    library();
    let p = app("untrusted");
    p.change_file(".cargo/config.toml", "[storage]\nprovider = 'local'\n");
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.provider must be configured by the user")
        .run();

    p.change_file(
        ".cargo/config.toml",
        r#"
        [alias]
        indirect = "redirect"
        redirect = ["build", "-Zbuild-cache", "--config", "destination.toml"]
    "#,
    );
    p.change_file("destination.toml", "[storage]\nprovider = 'local'\n");
    p.cargo("indirect")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] cannot select storage through `--config` in command alias `redirect`",
        )
        .run();

    // Cargo normally concatenates arrays found at different config levels.
    // A trusted executable must never receive a project-supplied argument.
    p.change_file(
        ".cargo/config.toml",
        "[storage.providers.local]\ncommand = ['--extra']\n",
    );
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_PROVIDER", "local")
        .arg("--config")
        .arg("storage.providers.local.endpoint='/tmp/unused'")
        .arg("--config")
        .arg("storage.providers.local.command=['/unused']")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] storage provider command must be configured by the user [..]",
        )
        .run();

    p.change_file(".cargo/config.toml", "");
    p.cargo("build -Zbuild-cache")
        .masquerade_as_nightly_cargo(&["build-cache"])
        .env("CARGO_STORAGE_PROVIDER", "local")
        .env("CARGO_STORAGE_ENDPOINT", "/tmp/unused")
        .with_status(101)
        .with_stderr_contains("[ERROR] storage.provider conflicts with [..]")
        .run();
}

#[cfg(target_os = "linux")]
mod startup {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::thread;

    // This test binary doubles as a standalone provider. There is no
    // executable to discover in PATH and no interpreter dependency.
    #[test]
    fn provider_process() {
        if !std::env::args().any(|arg| arg == "build_cache::ipc::startup::provider_process") {
            return;
        }
        let Some(socket) = std::env::var_os("CARGO_STORAGE_ENDPOINT") else {
            return;
        };
        let socket = Path::new(&socket);
        let runtime = socket.parent().unwrap();
        assert_eq!(std::env::current_dir().unwrap(), runtime);
        assert!(std::env::var_os("CARGO_MAKEFLAGS").is_none());
        assert!(std::env::var_os("CARGO_HOME").is_none());
        assert!(std::env::var_os("PRIVATE_INPUT").is_none());
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("starts")
            .unwrap()
            .write_all(b"+")
            .unwrap();
        if runtime.ends_with("slow") {
            thread::sleep(Duration::from_secs(30));
        }
        let server = Server::start(socket, &runtime.join("repository"));
        let start = Instant::now();
        while !runtime.join("stop").exists() && start.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(10));
        }
        drop(server);
        fs::write("stopped", "").unwrap();
    }

    fn configured(p: &Project, runtime: &Path) -> Execs {
        let endpoint = runtime.join("socket");
        let executable = std::env::current_exe().unwrap();
        let command = format!(
            "storage.providers.local.command=[{executable:?},'--exact','build_cache::ipc::startup::provider_process']"
        );
        let mut cmd = p.cargo("build -v -Zbuild-cache");
        cmd.masquerade_as_nightly_cargo(&["build-cache"])
            .env("CARGO_STORAGE_PROVIDER", "local")
            .env("LIB_INPUT", "alpha")
            .env("PRIVATE_INPUT", "not inherited")
            .arg("--config")
            .arg(r#"profile.dev.trim-paths="all""#)
            .arg("--config")
            .arg(format!("storage.providers.local.endpoint={endpoint:?}"))
            .arg("--config")
            .arg(command);
        cmd
    }

    #[cargo_test]
    fn explicit_startup_and_reuse() {
        library();
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path().join("private");
        let first = app("first");
        first.cargo("fetch").run();
        configured(&first, &runtime).arg("--offline").run();
        assert!(!runtime.exists());
        evict();
        configured(&app("seed"), &runtime).run();
        assert_eq!(fs::read(runtime.join("starts")).unwrap(), b"+");
        evict();
        let consumer = app("consumer");
        configured(&consumer, &runtime)
            .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
            .run();
        consumer
            .process(consumer.bin("app"))
            .with_stdout_data("alpha\n")
            .run();
        assert_eq!(fs::read(runtime.join("starts")).unwrap(), b"+");
        fs::write(runtime.join("stop"), "").unwrap();
        let start = Instant::now();
        while !runtime.join("stopped").exists() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cargo_test]
    fn unsafe_runtime_and_stale_endpoint_are_left_alone() {
        library();
        let temp = tempfile::tempdir().unwrap();
        let runtime = temp.path();
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o755)).unwrap();
        configured(&app("unsafe"), runtime).run();
        assert!(!runtime.join("starts").exists());
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = runtime.join("socket");
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        configured(&app("stale"), runtime).run();
        assert!(socket.exists());
        assert!(!runtime.join("starts").exists());
    }

    #[cargo_test]
    fn slow_start_and_incompatible_service_leave_local_builds_usable() {
        library();
        let temp = tempfile::tempdir().unwrap();
        let slow = temp.path().join("slow");
        let start = Instant::now();
        configured(&app("slow"), &slow).run();
        assert!(start.elapsed() < Duration::from_secs(15));
        assert_eq!(fs::read(slow.join("starts")).unwrap(), b"+");
        assert!(!slow.join("socket").exists());

        let runtime = temp.path().join("other");
        let server = Server::start(&runtime.join("socket"), &temp.path().join("repo"));
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        server.fault(Fault::WrongService);
        configured(&app("other"), &runtime).run();
        assert!(server.count("GetCapabilities") > 0);
        assert_eq!(server.count("Put"), 0);
        assert!(!runtime.join("starts").exists());
    }
}

#[cargo_test]
fn prefetch_skips_other_environment_variants() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let server = Server::start(&socket, &paths::root().join("remote"));
    for value in ["alpha", "beta", "gamma"] {
        build(&app(value), &socket).env("LIB_INPUT", value).run();
    }
    evict();
    let before = server.count("Get");
    let consumer = app("consumer");
    build(&consumer, &socket)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    consumer
        .process(consumer.bin("app"))
        .with_stdout_data("alpha\n")
        .run();
    // One index, one selected manifest and its two members.
    assert_eq!(server.count("Get") - before, 4);

    evict();
    let before = server.count("Get");
    let other = app("configured");
    build(&other, &socket)
        .env_remove("LIB_INPUT")
        .arg("--config")
        .arg("env.LIB_INPUT='beta'")
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    other
        .process(other.bin("app"))
        .with_stdout_data("beta\n")
        .run();
    if !cfg!(windows) {
        assert_eq!(server.count("Get") - before, 4);
    }
}

#[cargo_test]
fn source_publication_verifies_existing_snapshots_and_repairs_eviction() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let p = app("producer");
    let fetch = || {
        let mut cmd = p.cargo("fetch -Zsource-cache --config storage.build-cache-wait=10");
        cmd.masquerade_as_nightly_cargo(&["source-cache"])
            .env("CARGO_STORAGE_ENDPOINT", &socket)
            .env("CARGO_LOG", "cargo::shared_storage=trace");
        cmd
    };
    fetch().run();
    let puts = server.count("Put");
    assert_eq!(server.count("PutIf"), 2);
    fetch()
        .with_stderr_contains("[..]verified published source snapshot[..]")
        .run();
    assert_eq!(server.count("Put"), puts);
    // Preserve the repository identity and the indexes while losing payloads.
    repo.join("object").rm_rf();
    fetch().run();
    assert!(server.count("Put") > puts);
    repo.join("index").rm_rf();
    fetch().run();
    assert!(server.count("PutIf") > 2);
}

#[cargo_test]
fn combined_wait_reports_source_failure_even_with_fresh_compiler_outputs() {
    library();
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("socket");
    let repo = paths::root().join("shared");
    let server = Server::start(&socket, &repo);
    let p = app("producer");
    build(&p, &socket)
        .arg("--config")
        .arg("storage.build-cache-wait=10")
        .run();
    server.fault(Fault::RejectWrites);
    p.cargo("build -v -Zbuild-cache -Zsource-cache --config storage.build-cache-wait=10")
        .masquerade_as_nightly_cargo(&["build-cache", "source-cache"])
        .env("CARGO_STORAGE_ENDPOINT", &socket)
        .env("LIB_INPUT", "alpha")
        .arg("--config")
        .arg(r#"profile.dev.trim-paths="all""#)
        .with_status(101)
        .with_stderr_does_not_contain("[RUNNING] [..]rustc --crate-name [..]")
        .with_stderr_contains("[ERROR] storage publication incomplete [..]")
        .run();
    let status = || {
        let mut cmd = p.cargo("clean gc -Zgc -Zshared-object-storage --storage-report");
        cmd.masquerade_as_nightly_cargo(&["gc", "shared-object-storage"]);
        cmd
    };
    status()
        .with_stdout_contains(r#"[..]"pending_uploads":2[..]"#)
        .run();
    drop(server);
    let server = Server::start(&socket, &repo);
    p.cargo("clean gc -Zgc -Zshared-object-storage --storage-flush")
        .masquerade_as_nightly_cargo(&["gc", "shared-object-storage"])
        .env("CARGO_STORAGE_ENDPOINT", &socket)
        .run();
    assert_eq!(server.count("PutIf"), 2);
    status()
        .with_stdout_contains(r#"[..]"pending_uploads":0[..]"#)
        .run();
}
