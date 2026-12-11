//! A Debian package read before it is installed, and installing it with
//! `apt-get`, which brings in what it depends on.
//!
//! # Threat model
//!
//! A package is anyone's: downloaded, mailed or dropped on the Seat.
//!
//! - **Running what it holds before the person agrees**: reading it runs
//!   only `dpkg-deb --show`, which reads its control fields; its scripts
//!   run only once the person installs it, as root through `sudo`, as they
//!   would from a terminal: the app container bounds that root.
//! - **Arguments taken as options or commands**: programs run directly,
//!   never through a shell, each after `--`; the package's path is
//!   canonical, so absolute, which `apt-get` needs to take it as a file
//!   rather than a package's name, and the name read from it is checked
//!   to be a package's name before `dpkg-query` is asked of it.
//! - **Exhausting memory or hanging**: what the programs write is kept to
//!   [`MAX_OUTPUT`] bytes, and reading a package gives up after
//!   [`READ_TIMEOUT`].
//! - **Uninstalling what the Seat needs** ([`uninstall`]): only the one
//!   package `dpkg` says owns an app's entry, checked to be a package's
//!   name, and never one marked essential or of required or important
//!   priority.

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::ui::window::read_within;

/// The most of a program's output kept.
pub const MAX_OUTPUT: usize = 64 * 1024;
/// How long reading a package may take.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The fields `dpkg-deb` shows, one a line, the description last since it
/// takes several.
const SHOW_FORMAT: &str =
    "--showformat=${Package}\n${Version}\n${Architecture}\n${Installed-Size}\n${Description}\n";
/// Where `apt-get update` keeps the package lists it fetched.
const APT_LISTS: &str = "/var/lib/apt/lists";
/// The longest reason a failure is told with.
const MAX_REASON: usize = 200;

/// What a package says of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageInfo {
    /// Its name, as `apt` knows it.
    pub name: String,
    pub version: String,
    /// The architecture it is built for, or `all`.
    pub architecture: String,
    /// The bytes it takes once installed, when it says.
    pub installed_size: Option<u64>,
    /// Its one-line summary.
    pub summary: String,
    /// The first paragraph of its long description, on one line.
    pub description: String,
}

/// A package file, read, and how it stands on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The file, canonical.
    pub path: PathBuf,
    pub info: PackageInfo,
    /// This machine's architecture, as `dpkg` names it.
    pub host_architecture: String,
    /// The version of it installed already, if any.
    pub installed: Option<String>,
    /// What installing it does, against that version.
    pub action: InstallAction,
}

/// What installing a package does, against the version of it installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallAction {
    /// None is installed.
    Install,
    /// An older one is.
    Update,
    /// The same one is.
    Reinstall,
    /// A newer one is.
    Downgrade,
}

impl InstallAction {
    /// What installing does, from how the package's version compares
    /// with the one installed, if any.
    #[must_use]
    pub const fn against(installed: Option<Ordering>) -> Self {
        match installed {
            None => Self::Install,
            Some(Ordering::Greater) => Self::Update,
            Some(Ordering::Equal) => Self::Reinstall,
            Some(Ordering::Less) => Self::Downgrade,
        }
    }

    /// Its button's words.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Install => "Install",
            Self::Update => "Update",
            Self::Reinstall => "Reinstall",
            Self::Downgrade => "Downgrade",
        }
    }
}

impl Package {
    /// Reads the package file at `path`.
    ///
    /// # Errors
    ///
    /// Why it can't be installed, in words to show.
    pub fn read(path: &Path) -> Result<Self, String> {
        let path = std::fs::canonicalize(path).map_err(|_| "The file isn't there.".to_owned())?;
        // `apt-get` takes a file for a package only by this ending.
        if path.extension() != Some(OsStr::new("deb")) || !path.is_file() {
            return Err("This isn't a Debian package (.deb).".to_owned());
        }
        let info = output(
            Command::new("dpkg-deb")
                .arg(SHOW_FORMAT)
                .args(["--show", "--"])
                .arg(&path),
        )
        .ok()
        .and_then(|shown| parse_package_info(&shown))
        .ok_or_else(|| "This package is damaged or can't be read.".to_owned())?;
        let host_architecture = output(Command::new("dpkg").arg("--print-architecture"))
            .ok()
            .map(|architecture| architecture.trim().to_owned())
            .filter(|architecture| !architecture.is_empty())
            .ok_or_else(|| "This Seat can't install Debian packages.".to_owned())?;
        // `dpkg-query` fails for a package it has never heard of.
        let installed = output(
            Command::new("dpkg-query")
                .args(["--show", "--showformat=${Status}\t${Version}\n", "--"])
                .arg(&info.name),
        )
        .ok()
        .and_then(|status| parse_installed_status(&status));
        let action = InstallAction::against(
            installed
                .as_deref()
                .map(|installed| compare_versions(&info.version, installed)),
        );
        Ok(Self {
            path,
            info,
            host_architecture,
            installed,
            action,
        })
    }

    /// Whether it runs on this machine ([`arch_compatible`]).
    #[must_use]
    pub fn compatible(&self) -> bool {
        arch_compatible(&self.info.architecture, &self.host_architecture)
    }
}

/// What `dpkg-deb --show` wrote in [`SHOW_FORMAT`], read, when it names a
/// package, its version and architecture.
#[must_use]
pub fn parse_package_info(shown: &str) -> Option<PackageInfo> {
    let mut lines = shown.lines();
    let name = lines.next()?.trim();
    let version = lines.next()?.trim();
    let architecture = lines.next()?.trim();
    let size = lines.next()?.trim();
    let summary = lines.next().unwrap_or_default().trim();
    if !is_package_name(name) || version.is_empty() || architecture.is_empty() {
        return None;
    }
    // Each line of the long description starts with a space; ` .` stands
    // for an empty line, which ends the first paragraph.
    let description = lines
        .map(|line| line.strip_prefix(' ').unwrap_or(line).trim())
        .take_while(|line| *line != ".")
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Some(PackageInfo {
        name: name.to_owned(),
        version: version.to_owned(),
        architecture: architecture.to_owned(),
        // In KiB.
        installed_size: size.parse::<u64>().ok().map(|kib| kib.saturating_mul(1024)),
        summary: summary.to_owned(),
        description,
    })
}

/// The version installed, from what `dpkg-query` wrote as `${Status}`, a
/// tab and `${Version}`, when the package is installed: not only known,
/// or removed with its configuration left.
#[must_use]
pub fn parse_installed_status(status: &str) -> Option<String> {
    let (state, version) = status.lines().next()?.split_once('\t')?;
    let version = version.trim();
    (state.split_whitespace().nth(2) == Some("installed") && !version.is_empty())
        .then(|| version.to_owned())
}

/// How version `a` compares with `b`, as `dpkg` orders versions; greater
/// when it can't tell, so that installing replaces nothing newer unasked.
fn compare_versions(a: &str, b: &str) -> Ordering {
    let holds = |relation: &str| {
        output(Command::new("dpkg").args(["--compare-versions", "--", a, relation, b])).is_ok()
    };
    if holds("lt") {
        Ordering::Less
    } else if holds("eq") {
        Ordering::Equal
    } else {
        Ordering::Greater
    }
}

/// Whether a package built for `package` runs on a machine of `host`: one
/// built for it, or for any (`all`).
#[must_use]
pub fn arch_compatible(package: &str, host: &str) -> bool {
    package == "all" || package == host
}

/// Whether `name` is a package's name, as Debian's policy has it: two or
/// more lowercase letters, digits, `+`, `-` and `.`, starting with a
/// letter or digit.
fn is_package_name(name: &str) -> bool {
    name.len() >= 2
        && name
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"+-.".contains(&byte)
        })
}

/// What `apt-get` is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Fetching the package lists, which a new Seat lacks, to find what
    /// the package depends on.
    Updating,
    /// Installing it.
    Installing,
}

/// Installs the package file at `path` (canonical) with what it depends
/// on, as `action` has it, telling `step` what it does: first fetching
/// the package lists when there are none.
///
/// # Errors
///
/// Why it failed, as `apt-get` said it, in at most [`MAX_REASON`]
/// characters.
pub fn install(
    path: &Path,
    action: InstallAction,
    mut step: impl FnMut(Step),
) -> Result<(), String> {
    if !holds_package_lists(
        std::fs::read_dir(APT_LISTS)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name()),
    ) {
        step(Step::Updating);
        // Offline, a package that depends on nothing still installs.
        if let Err(reason) = apt_get(&["update".as_ref(), "-qq".as_ref()]) {
            tracing::warn!(reason, "the package lists couldn't be fetched");
        }
    }
    step(Step::Installing);
    apt_get(&install_args(path, action))
}

/// Uninstalls, with what it brought in that nothing else needs, the one
/// package that owns the app's entry at `entry`, as the app container
/// sees it; its name.
///
/// # Errors
///
/// Why: no package or several own the entry, the package is one the
/// system needs, or `apt-get` failed, as it said.
pub fn uninstall(entry: &Path) -> Result<String, String> {
    let owners = output(
        Command::new("dpkg-query")
            .arg("--search")
            .arg("--")
            .arg(entry),
    )
    .map_err(|_| "no package owns it".to_owned())?;
    let package = owning_package(&owners, entry)?;
    let fields = output(
        Command::new("dpkg-query")
            .args(["--show", "--showformat=${Essential}\n${Priority}\n", "--"])
            .arg(&package),
    )
    .map_err(|error| format!("its package couldn't be read: {error}"))?;
    if needed_by_system(&fields) {
        return Err("it is part of the system".to_owned());
    }
    apt_get(&["purge", "-y", "--", &package].map(OsStr::new))?;
    if let Err(error) = apt_get(&["autoremove", "-y"].map(OsStr::new)) {
        tracing::warn!(%error, package, "autoremove after uninstall failed");
    }
    Ok(package)
}

/// The one package `dpkg-query --search` says, in `owners`, owns the file
/// at `path`, by its name without its architecture.
///
/// # Errors
///
/// When it names none, several, or no package's name.
pub fn owning_package(owners: &str, path: &Path) -> Result<String, String> {
    let mut lines = owners.lines().filter(|line| !line.trim().is_empty());
    let (Some(line), None) = (lines.next(), lines.next()) else {
        return Err("no single package owns it".to_owned());
    };
    let packages = line
        .split_once(": ")
        .filter(|(_, owned)| Path::new(owned) == path)
        .map_or("", |(packages, _)| packages);
    let package = packages.split(':').next().unwrap_or_default();
    if packages.contains(", ") || !is_package_name(package) {
        return Err("no single package owns it".to_owned());
    }
    Ok(package.to_owned())
}

/// Whether the package whose `${Essential}` and `${Priority}` fields are
/// `fields`, one a line, is one the system needs.
#[must_use]
pub fn needed_by_system(fields: &str) -> bool {
    let mut lines = fields.lines().map(str::trim);
    let essential = lines.next() == Some("yes");
    let priority = lines.next().unwrap_or_default();
    essential || matches!(priority, "required" | "important")
}

/// `apt-get`'s arguments installing the package file at `path` as
/// `action` has it: the same version again, or an older one, only when
/// asked. A configuration file changed here is kept, never asked about.
#[must_use]
pub fn install_args(path: &Path, action: InstallAction) -> Vec<&OsStr> {
    let mut args: Vec<&OsStr> = [
        "install",
        "-y",
        "-o",
        "Dpkg::Options::=--force-confdef",
        "-o",
        "Dpkg::Options::=--force-confold",
    ]
    .map(OsStr::new)
    .into();
    match action {
        InstallAction::Reinstall => args.push("--reinstall".as_ref()),
        InstallAction::Downgrade => args.push("--allow-downgrades".as_ref()),
        InstallAction::Install | InstallAction::Update => {}
    }
    args.extend(["--".as_ref(), path.as_os_str()]);
    args
}

/// Whether the names in `apt`'s lists folder hold any package list.
#[must_use]
pub fn holds_package_lists(names: impl IntoIterator<Item = OsString>) -> bool {
    names.into_iter().any(|name| {
        let name = name.to_string_lossy();
        name.contains("_Packages") || name.ends_with("_InRelease")
    })
}

/// Runs `apt-get` with `args` as root, never asking anything: `env` sets
/// its frontend, which `sudo` would refuse to (`NOSETENV`).
fn apt_get(args: &[&OsStr]) -> Result<(), String> {
    let run = || -> io::Result<(bool, Vec<u8>)> {
        let (mut reader, writer) = io::pipe()?;
        let mut command = Command::new("sudo");
        command
            .args([
                "-n",
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "-o",
                "DPkg::Lock::Timeout=120",
            ])
            .args(args)
            .stdin(Stdio::null())
            .stdout(writer.try_clone()?)
            .stderr(writer);
        let child = command.spawn();
        // Its ends of the pipe closed, the output ends with the program.
        drop(command);
        let mut child = child?;
        let tail = read_tail(&mut reader, MAX_OUTPUT);
        Ok((child.wait()?.success(), tail))
    };
    match run() {
        Ok((true, _)) => Ok(()),
        Ok((false, output)) => Err(failure_reason(&String::from_utf8_lossy(&output))),
        Err(error) => Err(format!("apt-get couldn't run: {error}")),
    }
}

/// The last `limit` bytes `reader` gives before it ends.
fn read_tail(reader: &mut impl Read, limit: usize) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return tail,
            Ok(read) => {
                tail.extend_from_slice(&chunk[..read]);
                let over = tail.len().saturating_sub(limit);
                tail.drain(..over);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return tail,
        }
    }
}

/// Why `apt-get` failed, from what it wrote: its first error, else its
/// last line, cut to [`MAX_REASON`] characters.
#[must_use]
pub fn failure_reason(output: &str) -> String {
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let reason = lines
        .clone()
        .find_map(|line| line.strip_prefix("E: "))
        .or_else(|| lines.next_back())
        .unwrap_or("apt-get stopped without saying why");
    match reason.char_indices().nth(MAX_REASON) {
        Some((cut, _)) => format!("{}…", &reason[..cut]),
        None => reason.to_owned(),
    }
}

/// What `command` writes, when it succeeds within [`READ_TIMEOUT`] and
/// [`MAX_OUTPUT`] bytes; it is killed should it not.
fn output(command: &mut Command) -> io::Result<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let read = match child.stdout.take() {
        Some(stdout) => read_within(stdout, MAX_OUTPUT, READ_TIMEOUT),
        None => Err(io::ErrorKind::BrokenPipe.into()),
    };
    if read.is_err() {
        child.kill().ok();
    }
    let status = child.wait()?;
    let bytes = read?;
    if !status.success() {
        return Err(io::Error::other(format!("it ended with {status}")));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
