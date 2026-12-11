//! What the Activity Monitor reads of the system: the processor's busy
//! time, the memory and the disk, and each process, from Linux's `/proc`
//! ([`ProcSource`]) or, in tests, a scripted source. Reading is parsing
//! text: each parser takes the file's text and never panics.

use std::io;
use std::path::{Path, PathBuf};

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
    /// The disk the system runs from.
    pub disk: Usage,
    /// Its processes, kernel threads left out.
    pub processes: Vec<Process>,
}

/// Where the Activity Monitor reads the system from, and how it ends a
/// process.
pub trait SystemSource {
    /// The system now.
    fn sample(&mut self) -> Sample;
    /// Force-quits process `pid` if it still runs as `uid`.
    ///
    /// # Errors
    ///
    /// When it no longer runs, runs as another user, or can't be ended.
    fn kill(&mut self, pid: u32, uid: u32) -> io::Result<()>;
}

/// Why a process may not be force-quit by the monitor running as process
/// and user `own`, in words to show; none when it may: the system's first
/// process, the monitor itself and another user's processes are refused.
#[must_use]
pub fn refusal(process: &Process, (pid, uid): (u32, u32)) -> Option<&'static str> {
    if process.pid == 1 {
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

/// The processor ticks a process has used, from its `/proc/<pid>/stat`:
/// its user and system time, read after its name, which may hold spaces
/// and parentheses.
#[must_use]
pub fn parse_process_ticks(stat: &str) -> Option<u64> {
    let (_, after) = stat.rsplit_once(')')?;
    let mut fields = after.split_ascii_whitespace();
    // The state is field 3; user and system time are fields 14 and 15.
    let user: u64 = fields.nth(11)?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some(user.saturating_add(system))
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

/// The system as Linux's `/proc` shows it, and the disk at `/`.
#[derive(Debug)]
pub struct ProcSource {
    proc: PathBuf,
    disk: PathBuf,
}

impl Default for ProcSource {
    fn default() -> Self {
        Self::new("/proc", "/")
    }
}

impl ProcSource {
    /// Reads processes from `proc` and the disk holding `disk`.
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
        let ticks = parse_process_ticks(&self.read(dir.join("stat"))?)?;
        Some(Process {
            pid,
            name,
            uid,
            ticks,
            memory,
        })
    }

    fn disk(&self) -> Usage {
        rustix::fs::statvfs(&self.disk).map_or_else(
            |_| Usage::default(),
            |stat| {
                let block = stat.f_frsize;
                let total = stat.f_blocks.saturating_mul(block);
                let available = stat.f_bavail.saturating_mul(block);
                Usage {
                    used: total.saturating_sub(available),
                    total,
                }
            },
        )
    }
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

    #[cfg(target_os = "linux")]
    fn kill(&mut self, pid: u32, uid: u32) -> io::Result<()> {
        use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
        if pid <= 1 || pid == std::process::id() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this process can't be quit",
            ));
        }
        let raw = i32::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let pid_handle = Pid::from_raw(raw).ok_or(io::ErrorKind::InvalidInput)?;
        // The handle holds this very process: its user is checked after
        // it is taken, so a process that took its id since can't be hit.
        let handle = pidfd_open(pid_handle, PidfdFlags::empty())?;
        let runs_as = self.process(pid).map(|process| process.uid);
        if runs_as != Some(uid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "it runs as another user now",
            ));
        }
        pidfd_send_signal(&handle, Signal::KILL)?;
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn kill(&mut self, _pid: u32, _uid: u32) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "processes can be quit only on Linux",
        ))
    }
}
