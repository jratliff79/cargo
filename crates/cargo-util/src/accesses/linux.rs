//! Observe system calls through a seccomp user notification listener.
//!
//! The child installs a filter between fork and exec, and sends the listener
//! to a thread of this process. The kernel then suspends each selected call
//! until that thread has recorded it and let it continue. A tracer could do
//! the same, but would stop the child at every call and signal.

use std::collections::BTreeSet;
use std::ffi::{OsString, c_int, c_long, c_uint, c_ulong};
use std::fs;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use super::{Access, Observation, Unavailable};

/// `AUDIT_ARCH_X86_64` from `linux/audit.h`.
const NATIVE_ARCH: u32 = 0xc000_003e;

/// `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV` from `linux/seccomp.h`. A kernel
/// that accepts it can also continue a suspended call and reports when no
/// process uses the filter anymore.
const WAIT_KILLABLE: c_ulong = 1 << 5;

/// `SECCOMP_IOCTL_NOTIF_RECV` and `SECCOMP_IOCTL_NOTIF_SEND` from
/// `linux/seccomp.h`.
const RECEIVE: libc::Ioctl = exchange::<libc::seccomp_notif>(0);
const SEND: libc::Ioctl = exchange::<libc::seccomp_notif_resp>(1);

/// Encode an operation that passes a `T` in both directions, like `_IOWR`.
const fn exchange<T>(number: libc::Ioctl) -> libc::Ioctl {
    const READ_WRITE: libc::Ioctl = 3 << 30;
    const SECCOMP: libc::Ioctl = b'!' as libc::Ioctl;
    READ_WRITE | (size_of::<T>() as libc::Ioctl) << 16 | SECCOMP << 8 | number
}

/// Calls with this bit use the x32 ABI, which has its own call numbers.
const X32_BIT: u32 = 0x4000_0000;

/// Room for one file descriptor in a control message.
type Control = [u64; 4];

const OBSERVED: [c_long; 18] = [
    libc::SYS_access,
    libc::SYS_creat,
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_io_uring_setup,
    libc::SYS_lstat,
    libc::SYS_newfstatat,
    libc::SYS_open,
    libc::SYS_openat,
    libc::SYS_openat2,
    libc::SYS_readlink,
    libc::SYS_readlinkat,
    libc::SYS_socket,
    libc::SYS_stat,
    libc::SYS_statx,
    libc::SYS_uselib,
];

pub(super) fn attach(
    command: &mut Command,
    delegates: &[PathBuf],
) -> Option<Receiver<Observation>> {
    let (sender, observation) = channel();
    let delegates = delegates.to_vec();
    let Ok((ours, theirs)) = UnixStream::pair() else {
        return Some(observation);
    };
    let supervisor = thread::Builder::new()
        .name("cargo-observe".into())
        .spawn(move || {
            let observation = match receive_listener(&ours) {
                Some(listener) => Supervisor::new(listener, delegates).run(),
                None => Observation::Unavailable(Unavailable::Unsupported),
            };
            let _ = sender.send(observation);
        });
    if supervisor.is_err() {
        return Some(observation);
    }
    let filter = filter();
    // SAFETY: the closure runs between fork and exec, where another thread may
    // have held any lock. It only makes system calls and does not allocate.
    unsafe {
        command.pre_exec(move || {
            // The command must also run where observation is not possible. The
            // supervisor reports that when the socket closes without a message.
            if let Some(listener) = install(&filter) {
                send_listener(&theirs, listener);
                libc::close(listener);
            }
            Ok(())
        });
    }
    Some(observation)
}

/// Suspend the observed calls and allow every other call of the native ABI.
/// Suspend all calls of another ABI, since their numbers mean something else.
fn filter() -> Vec<libc::sock_filter> {
    const ARCH: u32 = std::mem::offset_of!(libc::seccomp_data, arch) as u32;
    const NUMBER: u32 = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
    let load = |offset| statement(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset);
    let suspend = statement(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_USER_NOTIF);
    let mut filter = vec![
        load(ARCH),
        jump(libc::BPF_JEQ, NATIVE_ARCH, 1, 0),
        suspend,
        load(NUMBER),
        jump(libc::BPF_JGE, X32_BIT, 0, 1),
        suspend,
    ];
    for number in OBSERVED {
        filter.extend([jump(libc::BPF_JEQ, number as u32, 0, 1), suspend]);
    }
    filter.push(statement(
        libc::BPF_RET | libc::BPF_K,
        libc::SECCOMP_RET_ALLOW,
    ));
    filter
}

fn statement(code: c_uint, operand: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k: operand,
    }
}

fn jump(test: c_uint, operand: u32, matched: u8, otherwise: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: (libc::BPF_JMP | test | libc::BPF_K) as u16,
        jt: matched,
        jf: otherwise,
        k: operand,
    }
}

/// Runs in the child after fork.
fn install(filter: &[libc::sock_filter]) -> Option<RawFd> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: the program outlives both calls, which copy it.
    let listener = unsafe {
        // Without privileges, a filter requires that no later exec gains any.
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return None;
        }
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | WAIT_KILLABLE,
            &raw const program,
        )
    };
    RawFd::try_from(listener).ok().filter(|fd| *fd >= 0)
}

/// Runs in the child after fork.
fn send_listener(socket: &UnixStream, listener: RawFd) {
    let mut byte = 0_u8;
    let mut control: Control = [0; 4];
    // SAFETY: all buffers outlive the call, and `control` is aligned and large
    // enough for one descriptor.
    unsafe {
        let mut data = one_byte(&mut byte);
        let message = message(&mut data, &mut control);
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as c_uint) as _;
        libc::CMSG_DATA(header)
            .cast::<RawFd>()
            .write_unaligned(listener);
        libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL);
    }
}

/// Return `None` if the child could not install its filter.
fn receive_listener(socket: &UnixStream) -> Option<OwnedFd> {
    let mut byte = 0_u8;
    let mut control: Control = [0; 4];
    // SAFETY: as for `send_listener`. A descriptor in the control message is
    // new and has no other owner.
    unsafe {
        let mut data = one_byte(&mut byte);
        let mut message = message(&mut data, &mut control);
        retry(|| libc::recvmsg(socket.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) as c_int)
            .ok()
            .filter(|received| *received > 0)?;
        let header = libc::CMSG_FIRSTHDR(&message);
        if header.is_null() || (*header).cmsg_type != libc::SCM_RIGHTS {
            return None;
        }
        let listener = libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned();
        Some(OwnedFd::from_raw_fd(listener))
    }
}

/// A stream socket needs at least one byte to carry a control message.
fn one_byte(byte: &mut u8) -> libc::iovec {
    libc::iovec {
        iov_base: (&raw mut *byte).cast(),
        iov_len: 1,
    }
}

fn message(data: &mut libc::iovec, control: &mut Control) -> libc::msghdr {
    // SAFETY: all fields are integers or pointers that may be null.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = data;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    // SAFETY: this only computes a length.
    message.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as c_uint) } as _;
    message
}

fn retry(mut call: impl FnMut() -> c_int) -> io::Result<c_int> {
    loop {
        let result = call();
        if result >= 0 {
            return Ok(result);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// How the path of a system call is passed.
enum PathArgument {
    /// Relative to the working directory.
    Direct(u64),
    /// Relative to a directory descriptor, which may also be the file itself.
    At { directory: c_int, path: u64 },
}

struct Supervisor {
    listener: OwnedFd,
    delegates: Vec<PathBuf>,
    /// Processes that run a delegate.
    delegated: BTreeSet<libc::pid_t>,
    /// The first undecodable request ends recording. The supervisor still
    /// has to let every later call continue.
    accesses: Result<Vec<Access>, Unavailable>,
}

impl Supervisor {
    fn new(listener: OwnedFd, delegates: Vec<PathBuf>) -> Self {
        Self {
            listener,
            delegates,
            delegated: BTreeSet::new(),
            accesses: Ok(Vec::new()),
        }
    }

    /// Serve requests until no process uses the filter.
    fn run(mut self) -> Observation {
        let listener = self.listener.as_raw_fd();
        loop {
            let mut poll = libc::pollfd {
                fd: listener,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `poll` is a valid array of one entry.
            if retry(|| unsafe { libc::poll(&mut poll, 1, -1) }).is_err() {
                self.accesses = Err(Unavailable::Undecodable);
                break;
            }
            if poll.revents & libc::POLLIN == 0 {
                break;
            }
            // SAFETY: the kernel requires a zeroed buffer of this type.
            let mut request: libc::seccomp_notif = unsafe { zeroed() };
            // SAFETY: `request` matches the type encoded in the operation.
            if unsafe { libc::ioctl(listener, RECEIVE, &mut request) } != 0 {
                // The caller was killed before the request could be received.
                continue;
            }
            self.record(&request);
            let mut response = libc::seccomp_notif_resp {
                id: request.id,
                val: 0,
                error: 0,
                flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
            };
            // SAFETY: `response` matches the type encoded in the operation. A
            // failure means that the caller no longer waits for an answer.
            unsafe { libc::ioctl(listener, SEND, &mut response) };
        }
        match self.accesses {
            Ok(accesses) => Observation::Complete(accesses),
            Err(reason) => Observation::Unavailable(reason),
        }
    }

    fn record(&mut self, request: &libc::seccomp_notif) {
        if self.accesses.is_err() {
            return;
        }
        let task = request.pid as libc::pid_t;
        let access = if self.is_delegated(task) {
            Some(None)
        } else {
            self.decode(task, &request.data)
        };
        match (access, &mut self.accesses) {
            (Some(Some(access)), Ok(accesses)) => accesses.push(access),
            (Some(None), _) | (_, Err(_)) => {}
            (None, accesses) => *accesses = Err(Unavailable::Undecodable),
        }
    }

    /// Return `None` for a request that cannot be decoded, and `Some(None)`
    /// for one without any effect.
    fn decode(&mut self, task: libc::pid_t, call: &libc::seccomp_data) -> Option<Option<Access>> {
        if call.arch != NATIVE_ARCH {
            return None;
        }
        let direct = PathArgument::Direct(call.args[0]);
        let at = PathArgument::At {
            directory: call.args[0] as c_int,
            path: call.args[1],
        };
        let access = match c_long::from(call.nr) {
            libc::SYS_open | libc::SYS_creat | libc::SYS_uselib => {
                Access::Open(resolve(task, direct)?.path)
            }
            libc::SYS_openat | libc::SYS_openat2 => Access::Open(resolve(task, at)?.path),
            libc::SYS_access | libc::SYS_lstat | libc::SYS_readlink | libc::SYS_stat => {
                Access::Inspect(resolve(task, direct)?.path)
            }
            libc::SYS_faccessat
            | libc::SYS_faccessat2
            | libc::SYS_newfstatat
            | libc::SYS_readlinkat
            | libc::SYS_statx => match resolve(task, at)? {
                // The process already holds this file.
                Resolved {
                    target: Target::Descriptor,
                    ..
                } => return Some(None),
                resolved => Access::Inspect(resolved.path),
            },
            libc::SYS_execve => return self.execute(task, resolve(task, direct)?.path),
            libc::SYS_execveat => return self.execute(task, resolve(task, at)?.path),
            libc::SYS_socket => Access::Socket,
            // A ring can open files without another system call.
            _ => return None,
        };
        Some(Some(access))
    }

    fn execute(&mut self, task: libc::pid_t, program: PathBuf) -> Option<Option<Access>> {
        if self.delegates.contains(&program) {
            self.delegated.insert(Status::read(task)?.process);
            return Some(None);
        }
        // A search for the delegate can fail in other directories first.
        let searching = !program.exists()
            && (self.delegates.iter()).any(|delegate| delegate.file_name() == program.file_name());
        Some((!searching).then_some(Access::Execute(program)))
    }

    fn is_delegated(&self, task: libc::pid_t) -> bool {
        if self.delegated.is_empty() {
            return false;
        }
        let supervisor = std::process::id() as libc::pid_t;
        let mut current = Status::read(task);
        while let Some(status) = current {
            if self.delegated.contains(&status.process) {
                return true;
            }
            if status.parent == supervisor || status.parent <= 1 {
                break;
            }
            current = Status::read(status.parent);
        }
        false
    }
}

/// The identity of a task according to `/proc/<task>/status`.
struct Status {
    process: libc::pid_t,
    parent: libc::pid_t,
}

impl Status {
    fn read(task: libc::pid_t) -> Option<Self> {
        let status = fs::read_to_string(format!("/proc/{task}/status")).ok()?;
        let field = |name| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
        };
        Some(Self {
            process: field("Tgid:")?,
            parent: field("PPid:")?,
        })
    }
}

enum Target {
    Path,
    /// The descriptor itself, selected by an empty path.
    Descriptor,
}

struct Resolved {
    path: PathBuf,
    target: Target,
}

/// Make a path absolute without following symbolic links.
fn resolve(task: libc::pid_t, argument: PathArgument) -> Option<Resolved> {
    let (directory, address) = match argument {
        PathArgument::Direct(path) => (libc::AT_FDCWD, path),
        PathArgument::At { directory, path } => (directory, path),
    };
    let base = || {
        fs::read_link(if directory == libc::AT_FDCWD {
            format!("/proc/{task}/cwd")
        } else {
            format!("/proc/{task}/fd/{directory}")
        })
        .ok()
    };
    // A null path also selects the descriptor itself.
    let path = if address == 0 {
        PathBuf::new()
    } else {
        read_path(task, address)?
    };
    Some(if path.as_os_str().is_empty() {
        Resolved {
            path: base()?,
            target: Target::Descriptor,
        }
    } else {
        Resolved {
            path: if path.is_absolute() {
                path
            } else {
                base()?.join(path)
            },
            target: Target::Path,
        }
    })
}

/// Copy a path out of a suspended process.
fn read_path(task: libc::pid_t, address: u64) -> Option<PathBuf> {
    const PAGE: usize = 4096;
    let mut bytes = Vec::new();
    let mut address = usize::try_from(address).ok()?;
    while bytes.len() < libc::PATH_MAX as usize {
        // The next page may not be mapped. Never ask for more than this one.
        let mut chunk = [0_u8; PAGE];
        let length = PAGE - address % PAGE;
        let local = libc::iovec {
            iov_base: chunk.as_mut_ptr().cast(),
            iov_len: length,
        };
        let remote = libc::iovec {
            iov_base: address as *mut _,
            iov_len: length,
        };
        // SAFETY: `local` describes writable memory. The kernel validates the
        // address in the other process.
        let read = unsafe { libc::process_vm_readv(task, &local, 1, &remote, 1, 0) };
        let read = usize::try_from(read).ok().filter(|read| *read != 0)?;
        if let Some(end) = chunk[..read].iter().position(|byte| *byte == 0) {
            bytes.extend_from_slice(&chunk[..end]);
            return Some(PathBuf::from(OsString::from_vec(bytes)));
        }
        bytes.extend_from_slice(&chunk[..read]);
        address += read;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::accesses::AccessRecorder;
    use crate::{ProcessBuilder, paths};

    fn run(script: &str, recorder: &AccessRecorder) -> Observation {
        let mut command = ProcessBuilder::new("/bin/sh");
        command.arg("-c").arg(script).cwd("/");
        command.record_accesses(recorder);
        let (_, result) =
            command.exec_with_streaming(&mut |_| Ok(()), &mut |_| Ok(()), true, false);
        result.unwrap();
        recorder.finish()
    }

    fn accesses(script: &str, recorder: &AccessRecorder) -> Vec<Access> {
        match run(script, recorder) {
            Observation::Complete(accesses) => accesses,
            Observation::Unavailable(reason) => panic!("{reason:?}"),
        }
    }

    fn program(name: &str) -> PathBuf {
        paths::resolve_executable(Path::new(name)).unwrap()
    }

    #[test]
    fn files_and_programs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("present");
        let missing = dir.path().join("missing");
        fs::write(&file, "").unwrap();
        let cat = program("cat");
        let script = format!(
            "test -e {}; cd {}; read x < present; {} present",
            missing.display(),
            dir.path().display(),
            cat.display()
        );
        let accesses = accesses(&script, &AccessRecorder::new());
        assert!(accesses.contains(&Access::Inspect(missing)), "{accesses:?}");
        assert!(accesses.contains(&Access::Execute(cat)), "{accesses:?}");
        // Both the shell and its child resolve the name in the new directory.
        let opened = accesses
            .iter()
            .filter(|access| **access == Access::Open(file.clone()))
            .count();
        assert_eq!(opened, 2, "{accesses:?}");
    }

    #[test]
    fn delegates_hide_their_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input");
        fs::write(&file, "").unwrap();
        let env = program("env");
        let script = format!(
            "{} {} {}",
            env.display(),
            program("cat").display(),
            file.display()
        );
        let read = Access::Open(file);
        assert!(accesses(&script, &AccessRecorder::new()).contains(&read));
        let recorder = AccessRecorder::new().delegate(env);
        // Keep the shell from replacing itself with the delegate.
        let accesses = accesses(&format!("{script}; true"), &recorder);
        assert!(!accesses.contains(&read), "{accesses:?}");
        assert!(
            accesses
                .iter()
                .all(|a| !matches!(a, Access::Execute(p) if p.ends_with("cat")))
        );
    }

    #[test]
    fn descendant_outlives_the_command() {
        let script = format!(
            "{} 3 </dev/null >/dev/null 2>&1 &",
            program("sleep").display()
        );
        assert_eq!(
            run(&script, &AccessRecorder::new()),
            Observation::Unavailable(Unavailable::Outlived)
        );
    }

    #[test]
    fn command_that_never_ran() {
        assert_eq!(
            AccessRecorder::new().finish(),
            Observation::Unavailable(Unavailable::NotRun)
        );
    }

    /// Only one listener can exist in a process tree. The inner command has
    /// to run regardless.
    #[test]
    fn nested_observation() {
        const NESTED: &str = "CARGO_UTIL_NESTED_OBSERVATION";
        if std::env::var_os(NESTED).is_some() {
            assert_eq!(
                run("true", &AccessRecorder::new()),
                Observation::Unavailable(Unavailable::Unsupported)
            );
            return;
        }
        let recorder = AccessRecorder::new();
        let mut command = ProcessBuilder::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("accesses::imp::tests::nested_observation")
            .env(NESTED, "1")
            .record_accesses(&recorder);
        let output = command
            .exec_with_streaming(&mut |_| Ok(()), &mut |_| Ok(()), true, false)
            .1
            .unwrap();
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(output.contains("1 passed"), "{output}");
        assert!(matches!(recorder.finish(), Observation::Complete(_)));
    }
}
