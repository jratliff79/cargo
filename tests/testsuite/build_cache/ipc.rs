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
        .with_stderr_contains("[RUNNING] [..]rustc --crate-name regdep [..]")
        .run();
    assert_eq!(server.count("PutIf"), writes);
    assert_eq!(server.count("Put"), puts);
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
