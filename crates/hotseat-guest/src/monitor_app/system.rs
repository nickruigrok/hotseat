//! What the Activity Monitor reads of the system: the processor's busy
//! time, the memory and the disk, and each process, from Linux's `/proc`
//! ([`ProcSource`]) or, in tests, a scripted source. Reading is parsing
//! text: each parser takes the file's text and never panics.

use std::io;
use std::path::{Path, PathBuf};

use crate::init::SEAT_HOME;

/// The most processes read in one sample.
const MAX_PROCESSES: usize = 4096;

/// The processor's time since boot, in clock ticks, all cores together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTimes {
    /// Ticks spent working.
    pub busy: u64,
    /// All ticks, idle ones too.
    pub total: u64,
}

/// A store's size and what of it is in use, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// What is in use.
    pub used: u64,
    /// The whole.
    pub total: u64,
}

/// A running process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    /// Its id.
    pub pid: u32,
    /// Its name, as the kernel knows it.
    pub name: String,
    /// The user it runs as.
    pub uid: u32,
    /// When it started, in clock ticks since boot (field 22 of `/proc/<pid>/stat`),
    /// distinguishing a reused PID from the process sampled earlier.
    pub started: u64,
    /// The processor ticks it has used.
    pub ticks: u64,
    /// The memory it holds, in bytes.
    pub memory: u64,
}

/// The system at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sample {
    /// The processor's time so far.
    pub cpu: CpuTimes,
    /// The memory.
    pub memory: Usage,
    /// The Seat's writable disk: the one holding its home.
    pub disk: Usage,
    /// Its processes, kernel threads left out.
    pub processes: Vec<Process>,
}

/// Where the Activity Monitor reads the system from, and how it ends a
/// process.
pub trait SystemSource {
    /// The system now.
    fn sample(&mut self) -> Sample;
    /// Force-quits process `pid` if it still runs as `uid` with start time
    /// `started`.
    ///
    /// # Errors
    ///
    /// When it no longer runs, its PID was reused, it runs as another user,
    /// or it can't be ended.
    fn kill(&mut self, pid: u32, uid: u32, started: u64) -> io::Result<()>;
    /// Asks process `pid` to quit, as [`SystemSource::kill`] checks it,
    /// letting it save and close first.
    ///
    /// # Errors
    ///
    /// As [`SystemSource::kill`]; and when the source can only force-quit.
    fn terminate(&mut self, _pid: u32, _uid: u32, _started: u64) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "processes can only be force quit here",
        ))
    }
}

/// Why a process may not be force-quit by the monitor running as process
/// and user `own`, in words to show; none when it may: the system's first
/// process, the monitor itself and another user's processes are refused.
#[must_use]
pub fn refusal(process: &Process, (pid, uid): (u32, u32)) -> Option<&'static str> {
    // Signalled, 0 would be the Monitor's own process group.
    if process.pid <= 1 {
        Some("The system's first process can't be quit.")
    } else if process.pid == pid {
        Some("The Activity Monitor can't quit itself.")
    } else if process.uid != uid {
        Some("Only your own processes can be quit.")
    } else {
        None
    }
}

/// The processor's times from `/proc/stat`'s first line.
#[must_use]
pub fn parse_cpu(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().next()?;
    let mut fields = line.split_ascii_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // user nice system idle iowait irq softirq steal; guest time is
    // counted in user time already.
    let ticks: Vec<u64> = fields
        .take(8)
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    if ticks.len() < 4 {
        return None;
    }
    let total = ticks
        .iter()
        .fold(0_u64, |sum, &tick| sum.saturating_add(tick));
    let idle = ticks[3].saturating_add(ticks.get(4).copied().unwrap_or(0));
    Some(CpuTimes {
        busy: total.saturating_sub(idle),
        total,
    })
}

/// The value of `key` in a `Key:   value kB` table, as `/proc/meminfo` and
/// `/proc/<pid>/status` are, as a number.
fn field(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?
        .split_ascii_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The memory in use from `/proc/meminfo`: all of it but what is
/// available.
#[must_use]
pub fn parse_meminfo(meminfo: &str) -> Option<Usage> {
    let total = field(meminfo, "MemTotal")?.saturating_mul(1024);
    let available = field(meminfo, "MemAvailable")?.saturating_mul(1024);
    Some(Usage {
        used: total.saturating_sub(available),
        total,
    })
}

/// The processor ticks a process has used and its start time in clock ticks
/// since boot, from its `/proc/<pid>/stat`, read after its name, which may
/// hold spaces and parentheses.
#[must_use]
pub fn parse_process_stat(stat: &str) -> Option<(u64, u64)> {
    let (_, after) = stat.rsplit_once(')')?;
    let mut fields = after.split_ascii_whitespace();
    // Field 3 is state; fields 14 and 15 are utime and stime; field 22 is starttime.
    let user: u64 = fields.nth(11)?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    let started: u64 = fields.nth(6)?.parse().ok()?;
    Some((user.saturating_add(system), started))
}

/// A process's name, real user and resident memory from its
/// `/proc/<pid>/status`; none for a kernel thread, which holds no memory
/// of its own.
#[must_use]
pub fn parse_status(status: &str) -> Option<(String, u32, u64)> {
    let name = status
        .lines()
        .find_map(|line| line.strip_prefix("Name:"))?
        .trim()
        .to_owned();
    let uid = u32::try_from(field(status, "Uid")?).ok()?;
    let memory = field(status, "VmRSS")?.saturating_mul(1024);
    Some((name, uid, memory))
}

/// The system as Linux's `/proc` shows it, and the disk holding the
/// Seat's home: in a microVM, its data disk, where `/` is the host's
/// shared folder (libkrun) or a read-only image (Firecracker).
#[derive(Debug)]
pub struct ProcSource {
    proc: PathBuf,
    disk: PathBuf,
}

impl Default for ProcSource {
    fn default() -> Self {
        Self::new("/proc", SEAT_HOME)
    }
}

impl ProcSource {
    /// Reads processes from `proc` and the disk holding `disk`, or the one
    /// holding `/` when `disk` can't be read.
    #[must_use]
    pub fn new(proc: impl Into<PathBuf>, disk: impl Into<PathBuf>) -> Self {
        Self {
            proc: proc.into(),
            disk: disk.into(),
        }
    }

    fn read(&self, path: impl AsRef<Path>) -> Option<String> {
        std::fs::read_to_string(self.proc.join(path)).ok()
    }

    /// Process `pid`, while it runs and isn't a kernel thread.
    fn process(&self, pid: u32) -> Option<Process> {
        let dir = PathBuf::from(pid.to_string());
        let (name, uid, memory) = parse_status(&self.read(dir.join("status"))?)?;
        let (ticks, started) = parse_process_stat(&self.read(dir.join("stat"))?)?;
        Some(Process {
            pid,
            name,
            uid,
            started,
            ticks,
            memory,
        })
    }

    fn disk(&self) -> Usage {
        stat_usage(&self.disk)
            .filter(|usage| usage.total > 0)
            .or_else(|| stat_usage("/"))
            .unwrap_or_default()
    }
}

fn stat_usage(path: impl AsRef<Path>) -> Option<Usage> {
    let stat = rustix::fs::statvfs(path.as_ref()).ok()?;
    let block = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    let total = stat.f_blocks.saturating_mul(block);
    let available = stat.f_bavail.saturating_mul(block);
    Some(Usage {
        used: total.saturating_sub(available),
        total,
    })
}

impl SystemSource for ProcSource {
    fn sample(&mut self) -> Sample {
        let processes = std::fs::read_dir(&self.proc)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .take(MAX_PROCESSES)
            .filter_map(|pid| self.process(pid))
            .collect();
        Sample {
            cpu: self
                .read("stat")
                .as_deref()
                .and_then(parse_cpu)
                .unwrap_or_default(),
            memory: self
                .read("meminfo")
                .as_deref()
                .and_then(parse_meminfo)
                .unwrap_or_default(),
            disk: self.disk(),
            processes,
        }
    }

    fn kill(&mut self, pid: u32, uid: u32, started: u64) -> io::Result<()> {
        self.signal(pid, uid, started, true)
    }

    fn terminate(&mut self, pid: u32, uid: u32, started: u64) -> io::Result<()> {
        self.signal(pid, uid, started, false)
    }
}

impl ProcSource {
    /// Ends process `pid`, by force or asking it to, once it is pinned and
    /// seen to still run as `uid` since `started`.
    #[cfg(target_os = "linux")]
    fn signal(&self, pid: u32, uid: u32, started: u64, force: bool) -> io::Result<()> {
        use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
        if pid <= 1 || pid == std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this process can't be quit",
            ));
        }
        let raw = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let pid_handle = Pid::from_raw(raw).ok_or(io::ErrorKind::InvalidInput)?;
        // Pin this exact task struct first, then re-verify both UID and start
        // time so neither a foreign user nor a reused PID can be signalled.
        let handle = pidfd_open(pid_handle, PidfdFlags::empty())?;
        let Some(current) = self.process(pid) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the process already ended",
            ));
        };
        if current.started != started {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the process already ended",
            ));
        }
        if current.uid != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "it runs as another user now",
            ));
        }
        let signal = if force { Signal::KILL } else { Signal::TERM };
        pidfd_send_signal(&handle, signal)?;
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    #[expect(clippy::unused_self, reason = "Linux's reads the process")]
    fn signal(&self, _pid: u32, _uid: u32, _started: u64, _force: bool) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "processes can be quit only on Linux",
        ))
    }
}
