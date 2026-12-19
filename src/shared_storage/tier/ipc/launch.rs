//! Serialize startup, including the readiness check. Only the client which
//! spawned a process can stop it, and only while waiting for its first reply.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::ensure;

use super::{Connection, remaining};
use crate::CargoResult;
use crate::shared_storage::locking;

fn pause(deadline: Instant) -> CargoResult<()> {
    thread::sleep(remaining(deadline)?.min(Duration::from_millis(5)));
    Ok(())
}

fn check_runtime(endpoint: &Path) -> CargoResult<&Path> {
    let runtime = endpoint
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    ensure!(
        endpoint.as_os_str().len() < 108 && endpoint.file_name().is_some(),
        "invalid storage socket path"
    );
    match fs::DirBuilder::new().mode(0o700).create(runtime) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    let meta = runtime.symlink_metadata()?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.is_dir()
            && meta.uid() == uid
            && meta.mode() & 0o077 == 0
            && fs::canonicalize(runtime)? == runtime,
        "storage startup requires a private user-owned runtime directory"
    );
    Ok(runtime)
}

fn listening_path(endpoint: &Path) -> CargoResult<bool> {
    match endpoint.symlink_metadata() {
        Ok(meta) => {
            ensure!(meta.file_type().is_socket(), "invalid storage endpoint");
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn connect(
    endpoint: &Path,
    mut command: Command,
    deadline: Instant,
) -> CargoResult<Connection> {
    let runtime = check_runtime(endpoint)?;
    if listening_path(endpoint)? {
        // Never unlink an existing socket, even when a handshake fails.
        return Connection::connect(endpoint, deadline);
    }
    let lock = runtime.join(".cargo-storage-start.lock");
    ensure!(endpoint != lock, "reserved storage endpoint");
    let _guard = loop {
        remaining(deadline)?;
        if let Some(guard) = locking::try_lock_exclusive(&lock)? {
            break guard;
        }
        pause(deadline)?;
    };
    if listening_path(endpoint)? {
        return Connection::connect(endpoint, deadline);
    }

    command
        .current_dir(runtime)
        .env_clear()
        .env("CARGO_STORAGE_ENDPOINT", endpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe system calls run between fork and exec.
    // Mark descriptors close-on-exec so the spawn error pipe still works.
    // Fail closed on kernels that cannot isolate inherited descriptors.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1
                || libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    remaining(deadline)?;
    let mut child = command.spawn()?;
    let result = (|| {
        loop {
            remaining(deadline)?;
            ensure!(
                child.try_wait()?.is_none(),
                "storage service exited before readiness"
            );
            if listening_path(endpoint)? {
                match Connection::connect(endpoint, deadline) {
                    // A bound socket can appear just before listen(2).
                    Err(err)
                        if err
                            .downcast_ref::<curl::Error>()
                            .is_some_and(|e| e.is_couldnt_connect()) => {}
                    result => break result,
                }
            }
            pause(deadline)?;
        }
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    // A ready service can outlive Cargo. Reap it if it exits while a long
    // build is still running, without holding any build or storage lock.
    let _ = thread::Builder::new()
        .name("cargo-storage-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    result
}
