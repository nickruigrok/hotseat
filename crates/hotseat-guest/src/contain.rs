//! The app container: where a microVM Seat's apps run, so they may become
//! root through `sudo` and install packages, while `hotseat-guest`, the
//! takeover it enforces and the way out to the host stay out of reach.
//!
//! As the VM's root, `hotseat-guest` starts itself again as
//! [`APP_HOST`], a fresh single-threaded process, which unshares a PID and
//! a mount namespace and forks once. The child is PID 1 of the new PID
//! namespace, the container's init. It
//!
//! 1. keeps its mounts to itself, mounts a `/proc` that shows only the
//!    container's processes (read-only where the kernel is configured
//!    through it), remounts `/` read-only so top-level symlinks such as
//!    `/lib` stay untouched on writable rootfs drivers, mounts the
//!    container's own writable overlays on `/usr`, `/etc`, `/var`, `/opt`
//!    and `/root` (on the Seat's data disk when it has one, so what apps
//!    install takes no memory), replaces `/dev` with a minimal read-only one
//!    without disks or vsock, mounts an empty read-only directory over
//!    [`PRIVATE_DIR`] and the data disk ([`crate::init::DATA_DIR`]), and
//!    remounts `/sys` and its submounts read-only;
//! 2. installs a seccomp filter ([`filter`]) that refuses vsock sockets,
//!    mounts, `setns`, kernel and clock control, `ptrace` and `io_uring`,
//!    for itself and every process after it (leaving `unshare` allowed so
//!    Chromium's own user-namespace sandbox keeps working while mounts,
//!    vsock and host-facing syscalls stay irrevocably blocked);
//! 3. keeps only [`KEPT_CAPABILITIES`] in its bounding set, so `sudo`
//!    makes root, but never a root that administers the kernel;
//! 4. stops being dumpable, so no root in the container reads its memory
//!    or descriptors;
//!
//! and then starts the apps `hotseat-guest` asks for, one
//! [`SpawnRequest`] per message on a `SOCK_SEQPACKET` socket pair, and
//! reaps them. When `hotseat-guest` closes the socket, the init stops the
//! apps and exits, which ends the namespace and everything left in it.
//!
//! The filter is installed without `no_new_privs`, which only root may do:
//! `sudo` stays setuid, and the filter stays on every process it starts,
//! irrevocably. Without a container, as under gVisor, apps start with
//! `no_new_privs` instead ([`crate::init::SeatUser::apply`]), so `sudo`
//! can never raise them.
//!
//! The messages, the filter and the capability sets are plain data, tested
//! on any platform; the system calls are Linux-only.

use std::ffi::OsString;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The hidden subcommand `hotseat-guest` starts the container's init with.
pub const APP_HOST: &str = "_app-host";
/// Where the guest keeps what apps must never see, such as the system
/// directories' writable layers; the container hides it.
pub const PRIVATE_DIR: &str = "/run/hotseat-private";
/// The largest message either side sends: a request carries an app's
/// arguments and environment.
pub const MAX_MESSAGE: usize = 256 * 1024;

// ---- Messages -----------------------------------------------------------

/// An app to start in the container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpawnRequest {
    /// The program, run directly, never through a shell.
    pub program: OsString,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Its whole environment.
    pub env: Vec<(OsString, OsString)>,
    /// Where it starts, if not where the container's init is.
    pub cwd: Option<PathBuf>,
    /// The user it runs as, if not root.
    pub uid: Option<u32>,
    /// The group it runs as, if not root's.
    pub gid: Option<u32>,
}

impl SpawnRequest {
    /// The command that starts the app on its own: in its own process
    /// group, with no input or output, and no supplementary groups when it
    /// drops root. Its errors go nowhere either: a chatty app would
    /// otherwise flood the guest's console, which the host logs.
    #[must_use]
    pub fn command(&self) -> Command {
        let mut command = self.base_command();
        // `Command` drops supplementary groups itself when root sets a user.
        if let Some(gid) = self.gid {
            command.gid(gid);
        }
        if let Some(uid) = self.uid {
            command.uid(uid);
        }
        command
    }

    /// The command without user or group switching, so [`sys::spawn_app`]
    /// can adjust `/proc/self/oom_score_adj` in the child while it still
    /// holds `CAP_SYS_RESOURCE` before dropping root.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn base_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .env_clear()
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        command
    }
}

/// What the container's init answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    /// The container is set up and takes requests.
    Ready,
    /// The app started.
    Started,
    /// Setting up or starting failed, and why.
    Failed(String),
}

/// One message, as JSON, for one `SOCK_SEQPACKET` packet.
///
/// # Errors
///
/// When it is larger than [`MAX_MESSAGE`].
pub fn encode<T: Serialize>(message: &T) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(message).map_err(io::Error::other)?;
    if bytes.len() > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a message to the app container is too large",
        ));
    }
    Ok(bytes)
}

/// The message in one packet.
///
/// # Errors
///
/// When it is larger than [`MAX_MESSAGE`] or not a `T`.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    if bytes.len() > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a message from the app container is too large",
        ));
    }
    serde_json::from_slice(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

// ---- Capabilities -------------------------------------------------------

/// Change any file's owner.
pub const CAP_CHOWN: u32 = 0;
/// Read, write and search any file.
pub const CAP_DAC_OVERRIDE: u32 = 1;
/// Read and search any file.
pub const CAP_DAC_READ_SEARCH: u32 = 2;
/// Act as any file's owner.
pub const CAP_FOWNER: u32 = 3;
/// Keep setuid and setgid bits on a changed file.
pub const CAP_FSETID: u32 = 4;
/// Signal any process.
pub const CAP_KILL: u32 = 5;
/// Become any group.
pub const CAP_SETGID: u32 = 6;
/// Become any user.
pub const CAP_SETUID: u32 = 7;
/// Drop capabilities from the bounding set.
pub const CAP_SETPCAP: u32 = 8;
/// Listen on ports below 1024.
pub const CAP_NET_BIND_SERVICE: u32 = 10;
/// Configure network interfaces and firewalls.
pub const CAP_NET_ADMIN: u32 = 12;
/// Open raw sockets.
pub const CAP_NET_RAW: u32 = 13;
/// Load kernel modules.
pub const CAP_SYS_MODULE: u32 = 16;
/// Open raw devices and I/O ports.
pub const CAP_SYS_RAWIO: u32 = 17;
/// `chroot`.
pub const CAP_SYS_CHROOT: u32 = 18;
/// Trace any process.
pub const CAP_SYS_PTRACE: u32 = 19;
/// Mount, namespaces and most of the kernel's administration.
pub const CAP_SYS_ADMIN: u32 = 21;
/// Reboot and load new kernels.
pub const CAP_SYS_BOOT: u32 = 22;
/// Set the clock.
pub const CAP_SYS_TIME: u32 = 25;
/// Make device nodes.
pub const CAP_MKNOD: u32 = 27;
/// Write to the audit log.
pub const CAP_AUDIT_WRITE: u32 = 29;
/// Configure auditing.
pub const CAP_AUDIT_CONTROL: u32 = 30;
/// Load BPF programs.
pub const CAP_BPF: u32 = 39;

/// What root in the container may still do: what `sudo`, `apt`, `dpkg`
/// and packages' scripts need (files, users, signals, `chroot`), low
/// ports, and the audit log's writes PAM makes. Every other capability
/// leaves the bounding set, so no process in the container ever gains it.
pub const KEPT_CAPABILITIES: &[u32] = &[
    CAP_CHOWN,
    CAP_DAC_OVERRIDE,
    CAP_DAC_READ_SEARCH,
    CAP_FOWNER,
    CAP_FSETID,
    CAP_KILL,
    CAP_SETGID,
    CAP_SETUID,
    CAP_SETPCAP,
    CAP_NET_BIND_SERVICE,
    CAP_SYS_CHROOT,
    CAP_AUDIT_WRITE,
];

/// The highest capability number dropped: past the kernel's last, the
/// kernel refuses with `EINVAL`, which is skipped.
pub const LAST_CAPABILITY: u32 = 63;

// ---- Seccomp ------------------------------------------------------------

/// One classic BPF instruction, laid out as the kernel's `sock_filter`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SockFilter {
    /// The opcode.
    pub code: u16,
    /// Instructions to skip when a jump's test holds.
    pub jt: u8,
    /// Instructions to skip when it fails.
    pub jf: u8,
    /// The constant.
    pub k: u32,
}

/// A system call architecture the filter knows: its audit id and its
/// system call numbers.
#[derive(Debug)]
pub struct Arch {
    /// `seccomp_data.arch` for its native system calls.
    pub audit: u32,
    /// The bit that marks another ABI's numbers on the same `arch`, such
    /// as x32's on x86-64; any number at or above it is refused.
    pub foreign_abi_bit: Option<u32>,
    /// `socket`, which is refused for `AF_VSOCK` only.
    pub socket: u32,
    /// `socketpair`, also refused for `AF_VSOCK` only.
    pub socketpair: u32,
    /// The system calls always refused, by name and number.
    pub blocked: &'static [(&'static str, u32)],
}

/// `AUDIT_ARCH_X86_64`.
pub const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
/// `AUDIT_ARCH_AARCH64`.
pub const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
/// `AF_VSOCK`, the address family that reaches the host.
pub const AF_VSOCK: u32 = 40;
/// `EPERM`, what refused system calls return.
pub const EPERM: u32 = 1;

/// x86-64's system calls (`arch/x86/entry/syscalls/syscall_64.tbl`).
pub const X86_64: Arch = Arch {
    audit: AUDIT_ARCH_X86_64,
    foreign_abi_bit: Some(0x4000_0000),
    socket: 41,
    socketpair: 53,
    blocked: &[
        ("mount", 165),
        ("umount2", 166),
        ("pivot_root", 155),
        ("setns", 308),
        ("open_tree", 428),
        ("move_mount", 429),
        ("fsopen", 430),
        ("fsconfig", 431),
        ("fsmount", 432),
        ("fspick", 433),
        ("mount_setattr", 442),
        ("open_by_handle_at", 304),
        ("reboot", 169),
        ("kexec_load", 246),
        ("kexec_file_load", 320),
        ("init_module", 175),
        ("finit_module", 313),
        ("delete_module", 176),
        ("bpf", 321),
        ("swapon", 167),
        ("swapoff", 168),
        ("perf_event_open", 298),
        ("acct", 163),
        ("clock_settime", 227),
        ("settimeofday", 164),
        ("adjtimex", 159),
        ("clock_adjtime", 305),
        ("add_key", 248),
        ("request_key", 249),
        ("keyctl", 250),
        ("ptrace", 101),
        ("process_vm_readv", 310),
        ("process_vm_writev", 311),
        ("pidfd_getfd", 438),
        ("io_uring_setup", 425),
        ("userfaultfd", 323),
    ],
};

/// arm64's system calls (`include/uapi/asm-generic/unistd.h`), which have
/// no `umount`, only `umount2`.
pub const AARCH64: Arch = Arch {
    audit: AUDIT_ARCH_AARCH64,
    foreign_abi_bit: None,
    socket: 198,
    socketpair: 199,
    blocked: &[
        ("mount", 40),
        ("umount2", 39),
        ("pivot_root", 41),
        ("setns", 268),
        ("open_tree", 428),
        ("move_mount", 429),
        ("fsopen", 430),
        ("fsconfig", 431),
        ("fsmount", 432),
        ("fspick", 433),
        ("mount_setattr", 442),
        ("open_by_handle_at", 265),
        ("reboot", 142),
        ("kexec_load", 104),
        ("kexec_file_load", 294),
        ("init_module", 105),
        ("finit_module", 273),
        ("delete_module", 106),
        ("bpf", 280),
        ("swapon", 224),
        ("swapoff", 225),
        ("perf_event_open", 241),
        ("acct", 89),
        ("clock_settime", 112),
        ("settimeofday", 170),
        ("adjtimex", 171),
        ("clock_adjtime", 266),
        ("add_key", 217),
        ("request_key", 218),
        ("keyctl", 219),
        ("ptrace", 117),
        ("process_vm_readv", 270),
        ("process_vm_writev", 271),
        ("pidfd_getfd", 438),
        ("io_uring_setup", 425),
        ("userfaultfd", 282),
    ],
};

/// The architecture this build runs on, if the filter knows it.
#[cfg(target_arch = "x86_64")]
pub const NATIVE: Option<&Arch> = Some(&X86_64);
/// The architecture this build runs on, if the filter knows it.
#[cfg(target_arch = "aarch64")]
pub const NATIVE: Option<&Arch> = Some(&AARCH64);
/// The architecture this build runs on, if the filter knows it.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub const NATIVE: Option<&Arch> = None;

/// `BPF_LD | BPF_W | BPF_ABS`: load a word of `seccomp_data`.
const LOAD: u16 = 0x20;
/// `BPF_JMP | BPF_JEQ | BPF_K`.
const JUMP_EQ: u16 = 0x15;
/// `BPF_JMP | BPF_JGE | BPF_K`.
const JUMP_GE: u16 = 0x35;
/// `BPF_RET | BPF_K`.
const RETURN: u16 = 0x06;
/// `seccomp_data.nr`.
const NR: u32 = 0;
/// `seccomp_data.arch`.
const ARCH: u32 = 4;
/// The low word of `seccomp_data.args[0]` on a little-endian machine: the
/// whole of `socket`'s `int` domain.
const ARG0: u32 = 16;
/// `SECCOMP_RET_ALLOW`.
pub const RET_ALLOW: u32 = 0x7FFF_0000;
/// `SECCOMP_RET_ERRNO | EPERM`.
pub const RET_EPERM: u32 = 0x0005_0000 | EPERM;
/// `SECCOMP_RET_KILL_PROCESS`: for another architecture's system calls,
/// which a process can only make by mistake or to get around the filter.
pub const RET_KILL: u32 = 0x8000_0000;

/// The seccomp program for `arch`: another architecture's system calls
/// kill the process; the blocked ones, and `socket`/`socketpair` with
/// `AF_VSOCK`, return `EPERM`; everything else is allowed.
///
/// # Errors
///
/// When a jump is too far for classic BPF, as with too many blocked calls.
pub fn filter(arch: &Arch) -> io::Result<Vec<SockFilter>> {
    // Layout: the architecture check, the comparisons, then three
    // returns and `socket`/`socketpair`'s domain check, so every jump is
    // forward.
    let compares = usize::from(arch.foreign_abi_bit.is_some()) + 2 + arch.blocked.len();
    let first_compare = 4;
    let allow = first_compare + compares;
    let deny = allow + 1;
    let socket = deny + 1;
    let jump = |from: usize, to: usize| {
        u8::try_from(to - from - 1).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the seccomp filter is too long",
            )
        })
    };
    let mut program = vec![
        statement(LOAD, ARCH),
        branch(JUMP_EQ, arch.audit, 1, 0),
        statement(RETURN, RET_KILL),
        statement(LOAD, NR),
    ];
    if let Some(bit) = arch.foreign_abi_bit {
        program.push(branch(JUMP_GE, bit, jump(program.len(), deny)?, 0));
    }
    for nr in [arch.socket, arch.socketpair] {
        program.push(branch(JUMP_EQ, nr, jump(program.len(), socket)?, 0));
    }
    for &(_, nr) in arch.blocked {
        program.push(branch(JUMP_EQ, nr, jump(program.len(), deny)?, 0));
    }
    program.extend([
        statement(RETURN, RET_ALLOW),
        statement(RETURN, RET_EPERM),
        statement(LOAD, ARG0),
        branch(JUMP_EQ, AF_VSOCK, 0, 1),
        statement(RETURN, RET_EPERM),
        statement(RETURN, RET_ALLOW),
    ]);
    Ok(program)
}

const fn statement(code: u16, k: u32) -> SockFilter {
    SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn branch(code: u16, k: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

#[cfg(target_os = "linux")]
pub use sys::{AppContainer, run_app_host};
#[cfg(target_os = "linux")]
pub(crate) use sys::{confine_unprivileged, spawn_app};

/// The system calls, all here so `unsafe` stays in one audited place:
/// `unshare`, `fork`, installing the filter, and `no_new_privs` for a
/// command's child.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod sys {
    use std::fs::{self, File};
    use std::io;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::fs::symlink;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command, ExitCode, Stdio};
    use std::sync::{Mutex, PoisonError};
    use std::thread;
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::{Errno, FdFlags, fcntl_setfd};
    use rustix::mount::{
        MountFlags, MountPropagationFlags, mount, mount_bind, mount_change, mount_move,
        mount_remount,
    };
    use rustix::net::sockopt::{Timeout, set_socket_timeout};
    use rustix::net::{
        AddressFamily, RecvFlags, SendFlags, Shutdown, SocketFlags, SocketType, recv, send,
        shutdown, socketpair,
    };
    use rustix::process::{
        DumpableBehavior, Pid, Signal, WaitOptions, getuid, set_dumpable_behavior,
        set_parent_process_death_signal, waitpid,
    };
    use rustix::thread::{
        CapabilitySet, CapabilitySets, UnshareFlags, capabilities,
        remove_capability_from_bounding_set, set_capabilities, set_no_new_privs, unshare_unsafe,
    };
    use serde::Serialize;

    use super::{
        APP_HOST, KEPT_CAPABILITIES, LAST_CAPABILITY, MAX_MESSAGE, NATIVE, PRIVATE_DIR, Reply,
        SockFilter, SpawnRequest, decode, encode, filter,
    };
    use crate::init::{
        DATA_DIR, OwnedChild, SEAT_HOME, is_mounted, mount_system_layers, reap_zombies,
        stop_all_processes,
    };

    // The filter is handed to the kernel as its own `sock_filter`s.
    const _: () = assert!(size_of::<SockFilter>() == size_of::<libc::sock_filter>());
    const _: () = assert!(align_of::<SockFilter>() == align_of::<libc::sock_filter>());

    /// The guest itself, by the kernel's link to its running binary, which
    /// nothing written to the file system since it started can replace.
    const SELF_EXE: &str = "/proc/self/exe";
    /// How long the guest waits for the container to answer.
    const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
    /// How long the container's apps get to exit when it stops.
    const STOP_GRACE: Duration = Duration::from_secs(3);
    /// How often a stopping guest checks the container exited.
    const STOP_POLL: Duration = Duration::from_millis(20);
    /// How often the container's init reaps between requests.
    const REAP_EVERY: Timespec = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    /// Where the kernel is configured through `/proc`: read-only inside.
    const READ_ONLY_PROC: &[&str] = &[
        "/proc/sys",
        "/proc/sysrq-trigger",
        "/proc/irq",
        "/proc/bus",
        "/proc/fs",
        "/proc/acpi",
    ];
    /// The devices apps get, bound from the VM's `/dev`.
    const DEVICES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];
    /// The links a `/dev` has.
    const DEV_LINKS: &[(&str, &str)] = &[
        ("ptmx", "pts/ptmx"),
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ];
    /// What apps must never see: the guest's private state, the data disk
    /// (apps reach its home and their writable layers only through their
    /// mounts), and the host's socket directory in a sandbox that has one.
    const HIDDEN: &[&str] = &[PRIVATE_DIR, DATA_DIR, "/run/hotseat-host"];

    /// The running app container: the guest's end of the socket to its
    /// init, started again if it ever stops.
    #[derive(Debug)]
    pub struct AppContainer {
        host: Mutex<Option<Host>>,
    }

    impl AppContainer {
        /// Starts the container, as the VM's root.
        ///
        /// # Errors
        ///
        /// When it can't be started or set up, as on a kernel without PID
        /// namespaces or seccomp filters, or without root.
        pub fn start() -> io::Result<Self> {
            Ok(Self {
                host: Mutex::new(Some(Host::start()?)),
            })
        }

        /// Starts `request`'s app in the container. A container that
        /// stopped is started again once, as a new one.
        ///
        /// # Errors
        ///
        /// When the container can't be reached or started, or the app
        /// can't be started.
        pub fn spawn(&self, request: &SpawnRequest) -> io::Result<()> {
            let message = encode(request)?;
            let mut host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
            let reply = match host.as_ref().map(|host| host.call(&message)) {
                Some(Ok(reply)) => reply,
                stopped => {
                    if let Some(Err(error)) = stopped {
                        tracing::warn!(%error, "the app container stopped; starting a new one");
                    }
                    *host = None;
                    host.insert(Host::start()?).call(&message)?
                }
            };
            match reply {
                Reply::Started => Ok(()),
                Reply::Failed(why) => Err(io::Error::other(why)),
                Reply::Ready => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the app container answered out of turn",
                )),
            }
        }
    }

    /// The container's starter process, which waits on the init, and the
    /// guest's end of the socket to the init.
    #[derive(Debug)]
    struct Host {
        socket: OwnedFd,
        process: OwnedChild,
    }

    impl Host {
        fn start() -> io::Result<Self> {
            let (socket, theirs) = socketpair(
                AddressFamily::UNIX,
                SocketType::SEQPACKET,
                SocketFlags::CLOEXEC,
                None,
            )?;
            set_socket_timeout(&socket, Timeout::Recv, Some(REPLY_TIMEOUT))?;
            set_socket_timeout(&socket, Timeout::Send, Some(REPLY_TIMEOUT))?;
            let process = {
                let mut command = Command::new(SELF_EXE);
                command
                    .arg0("hotseat-guest")
                    .arg(APP_HOST)
                    .env_clear()
                    .stdin(Stdio::from(theirs))
                    .stdout(Stdio::null());
                OwnedChild::spawn(&mut command)?
                // The command, and this process's copy of the container's
                // end, go here: when the container exits, its end closes.
            };
            let host = Self { socket, process };
            match host.receive()? {
                Reply::Ready => Ok(host),
                Reply::Failed(why) => Err(io::Error::other(format!(
                    "the app container couldn't be set up: {why}"
                ))),
                Reply::Started => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the app container answered out of turn",
                )),
            }
        }

        fn call(&self, message: &[u8]) -> io::Result<Reply> {
            send(&self.socket, message, SendFlags::NOSIGNAL)?;
            self.receive()
        }

        fn receive(&self) -> io::Result<Reply> {
            match receive(self.socket.as_fd())? {
                Some(bytes) => decode(&bytes),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the app container exited",
                )),
            }
        }
    }

    impl Drop for Host {
        fn drop(&mut self) {
            // The socket closing tells the init to stop its apps, which
            // get their grace to exit; then the init exits.
            let _ = shutdown(&self.socket, Shutdown::Both);
            let deadline = Instant::now() + STOP_GRACE + STOP_GRACE;
            while !self.process.has_exited() && Instant::now() < deadline {
                thread::sleep(STOP_POLL);
            }
            // Dropping `process` kills it if it is still running, and the
            // kernel kills its init with it (its parent-death signal).
        }
    }

    /// One packet; `None` when the other end closed.
    fn receive(socket: BorrowedFd<'_>) -> io::Result<Option<Vec<u8>>> {
        // One byte over the limit, so a larger packet shows as too large
        // instead of being cut to fit.
        let mut buffer = vec![0; MAX_MESSAGE + 1];
        loop {
            match recv(socket, &mut buffer[..], RecvFlags::empty()) {
                Ok((0, _)) => return Ok(None),
                Ok((length, _)) => {
                    buffer.truncate(length);
                    return Ok(Some(buffer));
                }
                Err(Errno::INTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
    }

    fn reply(socket: BorrowedFd<'_>, reply: &impl Serialize) -> io::Result<()> {
        send(socket, &encode(reply)?, SendFlags::NOSIGNAL)?;
        Ok(())
    }

    /// An app's `oom_score_adj`: when the VM runs out of memory, the kernel
    /// kills an app before the desktop, whose processes keep the `-1000`
    /// the guest takes at boot and so are never killed.
    const APP_OOM_SCORE_ADJ: &[u8] = b"200";

    /// Writes [`APP_OOM_SCORE_ADJ`] to `/proc/self/oom_score_adj` in the
    /// forked child using only async-signal-safe system calls, while the
    /// child still holds `CAP_SYS_RESOURCE` and before it drops root or
    /// runs any app code.
    fn write_oom_score_adj() {
        // SAFETY: the path is static and NUL-terminated; `open`, `write`
        // and `close` are async-signal-safe and allocate or lock nothing.
        let fd = unsafe {
            libc::open(
                c"/proc/self/oom_score_adj".as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return;
        }
        let mut written = 0;
        while written < APP_OOM_SCORE_ADJ.len() {
            // SAFETY: `APP_OOM_SCORE_ADJ[written..]` is a valid static slice.
            let count = unsafe {
                libc::write(
                    fd,
                    APP_OOM_SCORE_ADJ.as_ptr().add(written).cast(),
                    APP_OOM_SCORE_ADJ.len() - written,
                )
            };
            if count > 0 {
                written += usize::try_from(count).unwrap_or(APP_OOM_SCORE_ADJ.len());
            } else if count < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            } else {
                break;
            }
        }
        // SAFETY: `fd` was opened above and is closed once here.
        unsafe {
            libc::close(fd);
        }
    }

    /// Starts `request` as an app, setting its `oom_score_adj` (and
    /// `oom_score_adj_min` when root) to [`APP_OOM_SCORE_ADJ`] before
    /// dropping privileges or executing the app, so neither the app nor
    /// any child it forks ever inherits `-1000`.
    ///
    /// When `confine` is set (outside the app container), also sets
    /// `no_new_privs` and installs the seccomp filter after dropping root.
    ///
    /// # Errors
    ///
    /// When the app can't be started or privilege drop fails.
    pub(crate) fn spawn_app(request: &SpawnRequest, confine: bool) -> io::Result<Child> {
        let mut command = request.base_command();
        let uid = request.uid;
        let gid = request.gid;
        let program = confine
            .then(|| NATIVE.and_then(|arch| filter(arch).ok()))
            .flatten();
        // SAFETY: the closure runs in the forked child before `exec` and
        // makes only async-signal-safe calls (`open`/`write`/`close`,
        // `geteuid`/`setgroups`/`setgid`/`setuid`, `prctl`), allocating
        // and locking nothing (an `io::Error` from an errno is not boxed).
        unsafe {
            command.pre_exec(move || {
                write_oom_score_adj();
                if uid.is_some()
                    && libc::geteuid() == 0
                    && libc::setgroups(0, std::ptr::null()) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if let Some(gid) = gid
                    && libc::setgid(gid) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if let Some(uid) = uid
                    && libc::setuid(uid) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if confine {
                    set_no_new_privs(true).map_err(io::Error::from)?;
                    if let Some(program) = program.as_deref() {
                        install_filter_raw(program)?;
                    }
                }
                Ok(())
            });
        }
        command.spawn()
    }

    /// Makes `command`'s process unable to gain privileges (through setuid
    /// programs such as `sudo` or file capabilities) and installs the same
    /// seccomp filter as the app container, so any process started outside
    /// the container can never become root or reach `AF_VSOCK`.
    pub(crate) fn confine_unprivileged(command: &mut Command) {
        let program = NATIVE.and_then(|arch| filter(arch).ok());
        // SAFETY: the closure runs in the forked child before `exec`, where
        // only async-signal-safe calls are allowed: `program` is built
        // before `fork`, and the closure makes only `prctl` system calls,
        // allocating and locking nothing (an `io::Error` from an errno is
        // not boxed).
        unsafe {
            command.pre_exec(move || {
                set_no_new_privs(true).map_err(io::Error::from)?;
                if let Some(program) = program.as_deref() {
                    install_filter_raw(program)?;
                }
                Ok(())
            });
        }
    }

    /// [`super::APP_HOST`]: starts the container, its socket to the guest
    /// on standard input, and runs it until the guest closes the socket.
    pub fn run_app_host() -> ExitCode {
        let stdin = io::stdin();
        let socket = stdin.as_fd();
        match start_container(socket) {
            Ok(code) => code,
            Err(error) => {
                tracing::error!(%error, "the app container couldn't start");
                let _ = reply(socket, &Reply::Failed(error.to_string()));
                ExitCode::FAILURE
            }
        }
    }

    /// Unshares the namespaces and forks the container's init; returns how
    /// the init exited.
    fn start_container(socket: BorrowedFd<'_>) -> io::Result<ExitCode> {
        if !getuid().is_root() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the app container needs root",
            ));
        }
        let program = filter(NATIVE.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "the app container's filter doesn't know this architecture",
            )
        })?)?;
        // No app the init starts inherits the socket.
        fcntl_setfd(socket, FdFlags::CLOEXEC)?;
        // `unshare` and `fork` below are sound only in a process with one
        // thread; `APP_HOST` starts none, and this checks it.
        if fs::read_dir("/proc/self/task")?.count() != 1 {
            return Err(io::Error::other("the app container's starter has threads"));
        }
        // SAFETY: this process has one thread, checked above, so no other
        // thread shares, or could observe, what is unshared; and `FILES`,
        // the flag that makes `unshare` unsafe, isn't among them.
        unsafe { unshare_unsafe(UnshareFlags::NEWPID | UnshareFlags::NEWNS) }?;
        // SAFETY: with one thread, the child is a complete copy, with no
        // lock held by a thread that doesn't exist in it, so it may run any
        // code, as it does: it never returns into anything shared.
        match unsafe { libc::fork() } {
            -1 => Err(io::Error::last_os_error()),
            0 => Ok(init(socket, &program)),
            child => wait_for(child),
        }
    }

    /// The starter waits for the init, and exits as it did.
    fn wait_for(child: libc::pid_t) -> io::Result<ExitCode> {
        let pid = Pid::from_raw(child).ok_or_else(|| io::Error::other("fork gave no PID"))?;
        loop {
            match waitpid(Some(pid), WaitOptions::empty()) {
                Ok(Some((_, status))) => {
                    let code = status
                        .exit_status()
                        .and_then(|code| u8::try_from(code).ok())
                        .unwrap_or(1);
                    return Ok(ExitCode::from(code));
                }
                Ok(None) | Err(Errno::INTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
    }

    /// PID 1 of the container: sets it up, says so, and serves requests.
    fn init(socket: BorrowedFd<'_>, program: &[SockFilter]) -> ExitCode {
        if let Err(error) = contain(program).and_then(|()| reply(socket, &Reply::Ready)) {
            tracing::error!(%error, "the app container couldn't be set up");
            let _ = reply(socket, &Reply::Failed(error.to_string()));
            return ExitCode::FAILURE;
        }
        let served = serve(socket);
        // The guest is gone or stopping: the apps get their grace, then the
        // namespace ends with this process.
        stop_all_processes(STOP_GRACE);
        match served {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!(%error, "the app container stopped");
                ExitCode::FAILURE
            }
        }
    }

    /// Everything the container's init does before taking requests, in
    /// order: mounts while it may, then the filter, then capabilities.
    fn contain(program: &[SockFilter]) -> io::Result<()> {
        // If the starter is killed, the init and its namespace go too.
        set_parent_process_death_signal(Some(Signal::KILL))?;
        isolate_mounts()?;
        install_filter(program)?;
        drop_capabilities()?;
        // Root in the container can't read this process's memory or
        // descriptors through `/proc/1`.
        set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
        Ok(())
    }

    /// What the container's mount namespace shows apps.
    fn isolate_mounts() -> io::Result<()> {
        step(
            "keeping mounts private",
            mount_change(
                "/",
                MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
            ),
        )?;
        let pseudo = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
        step(
            "mounting /proc",
            mount("proc", "/proc", "proc", pseudo, c""),
        )?;
        for path in READ_ONLY_PROC {
            if Path::new(path).exists() {
                step(path, mount_bind(*path, *path))?;
                step(
                    path,
                    mount_remount(*path, MountFlags::BIND | MountFlags::RDONLY | pseudo, ""),
                )?;
            }
        }
        // Ensure `/home/seat` is its own `nosuid,nodev` child mount before
        // remounting `/` read-only: on drivers where `/` is writable and
        // `ensure_seat_home` kept `/home/seat` on `/` (such as Linux
        // `libkrun` when host UID matches `seat`), remounting `/` read-only
        // would otherwise make `/home/seat` read-only too.
        if !is_mounted(SEAT_HOME) && Path::new(SEAT_HOME).is_dir() {
            step(SEAT_HOME, mount_bind(SEAT_HOME, SEAT_HOME))?;
            match mount_remount(
                SEAT_HOME,
                MountFlags::BIND | MountFlags::NOSUID | MountFlags::NODEV,
                "",
            ) {
                Ok(()) | Err(Errno::ROFS) => {}
                Err(errno) => return step(SEAT_HOME, Err(errno)),
            }
        }
        // Remount `/` read-only in the container's mount namespace so
        // top-level symlinks such as `/lib` and `/lib64` can't be replaced
        // on drivers whose `/` is writable (libkrun virtiofs). Child mounts
        // (`/usr`, `/etc`, `/var`, `/opt`, `/root`, `/tmp`, `/run`,
        // `/home/seat`) stay writable.
        step(
            "making / read-only",
            mount_remount("/", MountFlags::BIND | MountFlags::RDONLY, ""),
        )?;
        // Mount a fresh container-private `tmpfs` and writable system
        // overlays inside this mount namespace so the root mount
        // namespace's `/usr` and `/etc` stay untouched: their layers are on
        // the data disk when there is one, else in the `tmpfs`.
        mount_system_layers();
        crate::init::ensure_container_localtime();
        minimal_dev()?;
        for dir in HIDDEN {
            if fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
                step(
                    dir,
                    mount(
                        "tmpfs",
                        *dir,
                        "tmpfs",
                        MountFlags::RDONLY | pseudo,
                        c"mode=000,size=4k",
                    ),
                )?;
            }
        }
        remount_sys_read_only(pseudo)?;
        Ok(())
    }

    /// Remounts `/sys` and every submount under it (such as `/sys/fs/cgroup`)
    /// read-only inside the container.
    fn remount_sys_read_only(pseudo: MountFlags) -> io::Result<()> {
        let mounts = fs::read_to_string("/proc/self/mounts")?;
        let mut targets: Vec<String> = mounts
            .lines()
            .filter_map(|line| line.split_whitespace().nth(1))
            .filter(|target| *target == "/sys" || target.starts_with("/sys/"))
            .map(str::to_owned)
            .collect();
        targets.sort_unstable();
        targets.dedup();
        for target in targets {
            step(
                &target,
                mount_remount(
                    target.as_str(),
                    MountFlags::BIND | MountFlags::RDONLY | pseudo,
                    "",
                ),
            )?;
        }
        Ok(())
    }

    /// Puts a `/dev` with only harmless devices, its own terminals and
    /// shared memory in place of the VM's, which has its disks and vsock.
    fn minimal_dev() -> io::Result<()> {
        let stage = Path::new(PRIVATE_DIR).join("app-dev");
        fs::create_dir_all(&stage)?;
        let flags = MountFlags::NOSUID | MountFlags::NOEXEC;
        step(
            "mounting /dev",
            mount("tmpfs", &stage, "tmpfs", flags, c"mode=0755,size=64k"),
        )?;
        for name in DEVICES {
            let device = Path::new("/dev").join(name);
            if device.exists() {
                let target = stage.join(name);
                File::create(&target)?;
                step(name, mount_bind(&device, &target))?;
            }
        }
        fs::create_dir(stage.join("pts"))?;
        step(
            "mounting /dev/pts",
            mount(
                "devpts",
                stage.join("pts"),
                "devpts",
                flags,
                c"newinstance,ptmxmode=0666,mode=0620,gid=5",
            ),
        )?;
        fs::create_dir(stage.join("shm"))?;
        step(
            "mounting /dev/shm",
            mount(
                "tmpfs",
                stage.join("shm"),
                "tmpfs",
                MountFlags::NOSUID | MountFlags::NODEV,
                c"mode=1777",
            ),
        )?;
        for (name, target) in DEV_LINKS {
            symlink(target, stage.join(name))?;
        }
        step(
            "making /dev read-only",
            mount_remount(&stage, MountFlags::RDONLY | flags, ""),
        )?;
        step("moving /dev", mount_move(&stage, "/dev"))?;
        let _ = fs::remove_dir(&stage);
        Ok(())
    }

    /// Raw async-signal-safe `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)`
    /// returning an unboxed errno `io::Error` on failure.
    fn install_filter_raw(program: &[SockFilter]) -> io::Result<()> {
        let Ok(len) = u16::try_from(program.len()) else {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        };
        let fprog = libc::sock_fprog {
            len,
            filter: program.as_ptr().cast::<libc::sock_filter>().cast_mut(),
        };
        // SAFETY: `SockFilter` has `sock_filter`'s layout (asserted above),
        // `fprog` points at `program`'s `len` instructions, and both live
        // across the call, in which the kernel copies them. All five
        // variadic arguments are passed at the `unsigned long` width the
        // kernel and libc wrappers (including musl) read.
        let installed = unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::c_ulong::from(libc::SECCOMP_MODE_FILTER),
                &raw const fprog,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        };
        if installed == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Installs `program` on this process and all it starts, without
    /// `no_new_privs`, as root may.
    fn install_filter(program: &[SockFilter]) -> io::Result<()> {
        install_filter_raw(program)
            .map_err(|error| io::Error::other(format!("installing the seccomp filter: {error}")))
    }

    /// Drops every capability but [`KEPT_CAPABILITIES`] from the bounding
    /// set, and from this process's own sets, except `CAP_SYS_RESOURCE`,
    /// which this init keeps only in its own effective and permitted sets
    /// (never the bounding or inheritable sets, so no `execve`'d app or
    /// `sudo` process ever gains it) so each forked child can write `+200`
    /// to `/proc/self/oom_score_adj` before dropping root or running
    /// `execve`, raising its `oom_score_adj_min` floor too.
    fn drop_capabilities() -> io::Result<()> {
        let mut kept = CapabilitySet::empty();
        for capability in 0..=LAST_CAPABILITY {
            let set = CapabilitySet::from_bits_retain(1 << capability);
            if KEPT_CAPABILITIES.contains(&capability) {
                kept |= set;
                continue;
            }
            match remove_capability_from_bounding_set(set) {
                // Past the kernel's last capability.
                Ok(()) | Err(Errno::INVAL) => {}
                Err(errno) => return Err(errno.into()),
            }
        }
        let current = step("reading capabilities", capabilities(None))?;
        let held = (kept | CapabilitySet::SYS_RESOURCE) & current.permitted;
        step(
            "dropping capabilities",
            set_capabilities(
                None,
                CapabilitySets {
                    effective: held,
                    permitted: held,
                    inheritable: CapabilitySet::empty(),
                },
            ),
        )
    }

    /// Starts the apps the guest asks for, reaping between requests, until
    /// the guest closes the socket.
    fn serve(socket: BorrowedFd<'_>) -> io::Result<()> {
        loop {
            reap_zombies();
            let mut fds = [PollFd::new(&socket, PollFlags::IN)];
            match poll(&mut fds, Some(&REAP_EVERY)) {
                Ok(0) | Err(Errno::INTR) => continue,
                Ok(_) => {}
                Err(errno) => return Err(errno.into()),
            }
            let Some(message) = receive(socket)? else {
                return Ok(());
            };
            let answer = match decode::<SpawnRequest>(&message)
                .and_then(|request| spawn_app(&request, false))
            {
                // The init reaps it when it exits.
                Ok(_child) => Reply::Started,
                Err(error) => Reply::Failed(error.to_string()),
            };
            reply(socket, &answer)?;
        }
    }

    /// `result`, with what was being done when it failed.
    fn step<T>(what: &str, result: rustix::io::Result<T>) -> io::Result<T> {
        result.map_err(|errno| io::Error::other(format!("{what}: {}", io::Error::from(errno))))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// `seccomp_data`, as the kernel lays it out for the filter.
    struct SeccompData {
        nr: u32,
        arch: u32,
        args: [u64; 6],
    }

    impl SeccompData {
        fn word(&self, offset: u32) -> u32 {
            match offset {
                0 => self.nr,
                4 => self.arch,
                // The instruction pointer, at 8, is never read.
                offset if (16..64).contains(&offset) && offset % 4 == 0 => {
                    let arg = self.args[usize::try_from((offset - 16) / 8).expect("index")];
                    if offset % 8 == 0 {
                        u32::try_from(arg & 0xFFFF_FFFF).expect("low word")
                    } else {
                        u32::try_from(arg >> 32).expect("high word")
                    }
                }
                _ => panic!("the filter read seccomp_data at {offset}"),
            }
        }
    }

    /// Runs a classic BPF seccomp program as the kernel does, for the
    /// instructions [`filter`] uses.
    fn run(program: &[SockFilter], data: &SeccompData) -> u32 {
        let mut accumulator = 0;
        let mut pc = 0;
        loop {
            let instruction = program[pc];
            pc += 1;
            match instruction.code {
                LOAD => accumulator = data.word(instruction.k),
                JUMP_EQ | JUMP_GE => {
                    let taken = if instruction.code == JUMP_EQ {
                        accumulator == instruction.k
                    } else {
                        accumulator >= instruction.k
                    };
                    pc += usize::from(if taken {
                        instruction.jt
                    } else {
                        instruction.jf
                    });
                }
                RETURN => return instruction.k,
                code => panic!("unknown instruction {code:#x}"),
            }
            assert!(pc < program.len(), "the program ran off its end");
        }
    }

    fn call(arch: &Arch, nr: u32, args: [u64; 6]) -> u32 {
        run(
            &filter(arch).expect("builds"),
            &SeccompData {
                nr,
                arch: arch.audit,
                args,
            },
        )
    }

    fn nr(arch: &Arch, name: &str) -> u32 {
        let Some(&(_, nr)) = arch.blocked.iter().find(|(blocked, _)| *blocked == name) else {
            panic!("{name} isn't blocked");
        };
        nr
    }

    const BLOCKED: &[&str] = &[
        "mount",
        "umount2",
        "pivot_root",
        "setns",
        "open_tree",
        "move_mount",
        "fsopen",
        "fsconfig",
        "fsmount",
        "fspick",
        "mount_setattr",
        "open_by_handle_at",
        "reboot",
        "kexec_load",
        "kexec_file_load",
        "init_module",
        "finit_module",
        "delete_module",
        "bpf",
        "swapon",
        "swapoff",
        "perf_event_open",
        "acct",
        "clock_settime",
        "settimeofday",
        "adjtimex",
        "clock_adjtime",
        "add_key",
        "request_key",
        "keyctl",
        "ptrace",
        "process_vm_readv",
        "process_vm_writev",
        "pidfd_getfd",
        "io_uring_setup",
        "userfaultfd",
    ];

    #[test]
    fn both_architectures_block_the_same_calls_by_their_own_numbers() {
        for arch in [&X86_64, &AARCH64] {
            let names: BTreeSet<&str> = arch.blocked.iter().map(|(name, _)| *name).collect();
            assert_eq!(names, BLOCKED.iter().copied().collect(), "{arch:?}");
            let numbers: BTreeSet<u32> = arch.blocked.iter().map(|(_, nr)| *nr).collect();
            assert_eq!(numbers.len(), arch.blocked.len(), "no number twice");
            assert!(!numbers.contains(&arch.socket));
            assert!(!numbers.contains(&arch.socketpair));
            assert_ne!(arch.socket, arch.socketpair);
        }
        // arm64's numbers differ from x86-64's but for the calls added
        // to every architecture at once.
        assert_eq!(nr(&X86_64, "mount"), 165);
        assert_eq!(nr(&AARCH64, "mount"), 40);
        assert_eq!(
            nr(&X86_64, "io_uring_setup"),
            nr(&AARCH64, "io_uring_setup")
        );
    }

    #[test]
    fn every_blocked_call_returns_eperm_on_both_architectures() {
        for arch in [&X86_64, &AARCH64] {
            for &(name, nr) in arch.blocked {
                assert_eq!(call(arch, nr, [0; 6]), RET_EPERM, "{name} on {arch:?}");
            }
        }
    }

    #[test]
    fn vsock_sockets_are_refused_and_others_allowed() {
        const AF_UNIX: u64 = 1;
        const AF_INET: u64 = 2;
        const AF_INET6: u64 = 10;
        const AF_NETLINK: u64 = 16;
        for arch in [&X86_64, &AARCH64] {
            for nr in [arch.socket, arch.socketpair] {
                let open = |domain| call(arch, nr, [domain, 1, 0, 0, 0, 0]);
                assert_eq!(open(u64::from(AF_VSOCK)), RET_EPERM, "{nr} on {arch:?}");
                // The kernel reads the domain as an `int`: high bits don't
                // hide it.
                assert_eq!(open(0xFFFF_FFFF_0000_0028), RET_EPERM, "{nr} on {arch:?}");
                for domain in [AF_UNIX, AF_INET, AF_INET6, AF_NETLINK] {
                    assert_eq!(open(domain), RET_ALLOW, "{nr}/{domain} on {arch:?}");
                }
            }
        }
    }

    #[test]
    fn everyday_calls_are_allowed_on_both_architectures() {
        let x86_64 = [
            ("read", 0),
            ("write", 1),
            ("openat", 257),
            ("execve", 59),
            ("fork", 57),
            ("clone", 56),
            ("clone3", 435),
            // Allowed so Chromium's user-namespace sandbox works on Firecracker;
            // CAP_SYS_ADMIN is dropped and mounts/setns/vsock stay blocked.
            ("unshare", 272),
            ("setuid", 105),
            ("setgid", 106),
            ("chroot", 161),
            ("chown", 92),
            ("fchownat", 260),
        ];
        let aarch64 = [
            ("read", 63),
            ("write", 64),
            ("openat", 56),
            ("execve", 221),
            ("clone", 220),
            ("clone3", 435),
            ("unshare", 97),
            ("setuid", 146),
            ("setgid", 144),
            ("chroot", 51),
            ("fchownat", 54),
        ];
        for (arch, calls) in [(&X86_64, &x86_64[..]), (&AARCH64, &aarch64[..])] {
            for &(name, nr) in calls {
                assert_eq!(call(arch, nr, [0; 6]), RET_ALLOW, "{name} on {arch:?}");
            }
        }
    }

    #[test]
    fn another_architectures_calls_kill_the_process() {
        const AUDIT_ARCH_I386: u32 = 0x4000_0003;
        const AUDIT_ARCH_ARM: u32 = 0x4000_0028;
        for (arch, foreign) in [
            (&X86_64, AUDIT_ARCH_I386),
            (&X86_64, AUDIT_ARCH_AARCH64),
            (&AARCH64, AUDIT_ARCH_ARM),
            (&AARCH64, AUDIT_ARCH_X86_64),
        ] {
            let program = filter(arch).expect("builds");
            for nr in [0, 1, 21, 165] {
                let data = SeccompData {
                    nr,
                    arch: foreign,
                    args: [0; 6],
                };
                assert_eq!(run(&program, &data), RET_KILL, "{foreign:#x} on {arch:?}");
            }
        }
    }

    #[test]
    fn x32_calls_on_x86_64_are_refused() {
        let x32 = 0x4000_0000;
        for nr in [x32, x32 + 165, x32 + 41, u32::MAX] {
            assert_eq!(call(&X86_64, nr, [40, 0, 0, 0, 0, 0]), RET_EPERM, "{nr:#x}");
        }
    }

    #[test]
    fn the_container_never_keeps_what_administers_the_kernel() {
        for never in [
            CAP_SYS_ADMIN,
            CAP_SYS_PTRACE,
            CAP_SYS_BOOT,
            CAP_SYS_MODULE,
            CAP_SYS_RAWIO,
            CAP_SYS_TIME,
            CAP_NET_ADMIN,
            CAP_NET_RAW,
            CAP_MKNOD,
            CAP_BPF,
            CAP_AUDIT_CONTROL,
        ] {
            assert!(!KEPT_CAPABILITIES.contains(&never), "{never}");
        }
        for kept in [CAP_SETUID, CAP_SETGID, CAP_CHOWN, CAP_DAC_OVERRIDE] {
            assert!(KEPT_CAPABILITIES.contains(&kept), "{kept}");
        }
        assert!(KEPT_CAPABILITIES.iter().all(|&cap| cap <= LAST_CAPABILITY));
    }

    #[test]
    fn requests_and_replies_cross_in_one_packet_each() {
        let request = SpawnRequest {
            program: "/usr/bin/foot".into(),
            args: vec!["/bin/bash".into(), "a b".into()],
            env: vec![("HOME".into(), "/home/seat".into())],
            cwd: Some("/home/seat".into()),
            uid: Some(1000),
            gid: Some(1000),
        };
        let bytes = encode(&request).expect("encodes");
        assert_eq!(decode::<SpawnRequest>(&bytes).expect("decodes"), request);
        for reply in [
            Reply::Ready,
            Reply::Started,
            Reply::Failed("no such file".into()),
        ] {
            let bytes = encode(&reply).expect("encodes");
            assert_eq!(decode::<Reply>(&bytes).expect("decodes"), reply);
        }
        assert_eq!(encode(&Reply::Ready).expect("encodes"), b"\"ready\"");
    }

    #[test]
    fn oversized_or_malformed_messages_are_refused() {
        let huge = SpawnRequest {
            program: "x".into(),
            args: vec![OsString::from("a".repeat(MAX_MESSAGE))],
            env: Vec::new(),
            cwd: None,
            uid: None,
            gid: None,
        };
        assert_eq!(
            encode(&huge).expect_err("too large").kind(),
            io::ErrorKind::InvalidInput
        );
        let packet = vec![b' '; MAX_MESSAGE + 1];
        assert_eq!(
            decode::<Reply>(&packet).expect_err("too large").kind(),
            io::ErrorKind::InvalidData
        );
        for garbage in [&b""[..], b"{", b"\"exploded\"", b"{\"program\":1}"] {
            assert_eq!(
                decode::<Reply>(garbage).expect_err("refused").kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn a_request_starts_its_app_with_only_its_environment() {
        let out = std::env::temp_dir().join(format!("hotseat-contain-{}", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let request = SpawnRequest {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!(
                    "env > {0}.tmp; pwd -P >> {0}.tmp; mv {0}.tmp {0}",
                    out.display()
                )
                .into(),
            ],
            env: vec![("ONLY".into(), "this".into())],
            cwd: Some(std::env::temp_dir().canonicalize().expect("a temp dir")),
            uid: None,
            gid: None,
        };
        let mut child = request.command().spawn().expect("starts");
        assert!(child.wait().expect("waits").success());
        let written = std::fs::read_to_string(&out).expect("written");
        let _ = std::fs::remove_file(&out);
        let names: BTreeSet<&str> = written
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .filter(|name| !matches!(*name, "PWD" | "SHLVL" | "_" | "OLDPWD"))
            .collect();
        assert_eq!(names, BTreeSet::from(["ONLY"]));
        assert!(written.ends_with(&format!(
            "{}\n",
            request.cwd.as_ref().expect("cwd").display()
        )));
    }

    /// The tables against the C library's, on the platform that has them.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn the_native_table_matches_the_c_librarys_numbers() {
        let arch = NATIVE.expect("a known architecture");
        let libc_numbers: &[(&str, libc::c_long)] = &[
            ("mount", libc::SYS_mount),
            ("umount2", libc::SYS_umount2),
            ("pivot_root", libc::SYS_pivot_root),
            ("setns", libc::SYS_setns),
            ("open_tree", libc::SYS_open_tree),
            ("move_mount", libc::SYS_move_mount),
            ("fsopen", libc::SYS_fsopen),
            ("fsconfig", libc::SYS_fsconfig),
            ("fsmount", libc::SYS_fsmount),
            ("fspick", libc::SYS_fspick),
            ("mount_setattr", libc::SYS_mount_setattr),
            ("open_by_handle_at", libc::SYS_open_by_handle_at),
            ("reboot", libc::SYS_reboot),
            ("kexec_load", libc::SYS_kexec_load),
            ("kexec_file_load", libc::SYS_kexec_file_load),
            ("init_module", libc::SYS_init_module),
            ("finit_module", libc::SYS_finit_module),
            ("delete_module", libc::SYS_delete_module),
            ("bpf", libc::SYS_bpf),
            ("swapon", libc::SYS_swapon),
            ("swapoff", libc::SYS_swapoff),
            ("perf_event_open", libc::SYS_perf_event_open),
            ("acct", libc::SYS_acct),
            ("clock_settime", libc::SYS_clock_settime),
            ("settimeofday", libc::SYS_settimeofday),
            ("adjtimex", libc::SYS_adjtimex),
            ("clock_adjtime", libc::SYS_clock_adjtime),
            ("add_key", libc::SYS_add_key),
            ("request_key", libc::SYS_request_key),
            ("keyctl", libc::SYS_keyctl),
            ("ptrace", libc::SYS_ptrace),
            ("process_vm_readv", libc::SYS_process_vm_readv),
            ("process_vm_writev", libc::SYS_process_vm_writev),
            ("pidfd_getfd", libc::SYS_pidfd_getfd),
            ("io_uring_setup", libc::SYS_io_uring_setup),
            ("userfaultfd", libc::SYS_userfaultfd),
        ];
        for &(name, number) in libc_numbers {
            assert_eq!(libc::c_long::from(nr(arch, name)), number, "{name}");
        }
        assert_eq!(libc::c_long::from(arch.socket), libc::SYS_socket);
        assert_eq!(libc::c_long::from(arch.socketpair), libc::SYS_socketpair);
        assert_eq!(AF_VSOCK, u32::try_from(libc::AF_VSOCK).expect("AF_VSOCK"));
        assert_eq!(RET_ALLOW, libc::SECCOMP_RET_ALLOW);
        assert_eq!(RET_KILL, libc::SECCOMP_RET_KILL_PROCESS);
        assert_eq!(
            RET_EPERM,
            libc::SECCOMP_RET_ERRNO | u32::try_from(libc::EPERM).expect("EPERM")
        );
    }

    /// Verifies that the real Linux kernel accepts [`filter`], enforces
    /// `no_new_privs` and seccomp filter mode, rejects `AF_VSOCK` and
    /// `mount` with `EPERM`, and still allows `AF_UNIX` sockets.
    #[cfg(target_os = "linux")]
    #[test]
    fn confine_unprivileged_enforces_real_kernel_seccomp() {
        let exe = std::env::current_exe().expect("test executable");
        let mut command = Command::new(exe);
        command
            .args([
                "--exact",
                "contain::tests::probe_confined_child",
                "--nocapture",
            ])
            .env("HOTSEAT_CONTAIN_PROBE", "1");
        confine_unprivileged(&mut command);
        let output = command.output().expect("runs confined probe");
        assert!(
            output.status.success(),
            "confined probe failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// Child half of [`confine_unprivileged_enforces_real_kernel_seccomp`].
    #[cfg(target_os = "linux")]
    #[test]
    fn probe_confined_child() {
        if std::env::var_os("HOTSEAT_CONTAIN_PROBE").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return;
        }
        let status = std::fs::read_to_string("/proc/self/status").expect("reads /proc/self/status");
        assert!(
            status.lines().any(|line| line == "NoNewPrivs:\t1"),
            "expected NoNewPrivs=1 in:\n{status}"
        );
        assert!(
            status.lines().any(|line| line == "Seccomp:\t2"),
            "expected Seccomp=2 (filter) in:\n{status}"
        );
        let vsock = rustix::net::AddressFamily::from_raw(40);
        assert_eq!(
            rustix::net::socket(vsock, rustix::net::SocketType::STREAM, None).expect_err("blocked"),
            rustix::io::Errno::PERM
        );
        assert_eq!(
            rustix::net::socketpair(
                vsock,
                rustix::net::SocketType::STREAM,
                rustix::net::SocketFlags::CLOEXEC,
                None,
            )
            .expect_err("blocked"),
            rustix::io::Errno::PERM
        );
        assert_eq!(
            rustix::mount::mount(
                "tmpfs",
                "/tmp",
                "tmpfs",
                rustix::mount::MountFlags::empty(),
                c"",
            )
            .expect_err("blocked"),
            rustix::io::Errno::PERM
        );
        rustix::net::socket(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::STREAM,
            None,
        )
        .expect("AF_UNIX stays allowed");
    }

    /// Verifies that [`spawn_app`] sets `oom_score_adj` before `exec`, so
    /// both the launched app and any child it forks immediately inherit
    /// `200`.
    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_app_sets_oom_score_adj_before_exec_and_inherits_to_children() {
        let current: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(1000);
        if current > 200 {
            return;
        }
        let out =
            std::env::temp_dir().join(format!("hotseat-oom-score-test-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let request = SpawnRequest {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!(
                    "cat /proc/self/oom_score_adj > {0}; /bin/sh -c 'cat /proc/self/oom_score_adj' >> {0}",
                    out.display()
                )
                .into(),
            ],
            env: Vec::new(),
            cwd: None,
            uid: None,
            gid: None,
        };
        let mut child = spawn_app(&request, false).expect("spawns app");
        assert!(child.wait().expect("waits").success());
        let written = std::fs::read_to_string(&out).expect("reads output");
        let _ = std::fs::remove_file(&out);
        let scores: Vec<&str> = written.lines().map(str::trim).collect();
        assert_eq!(scores, vec!["200", "200"]);
    }
}
