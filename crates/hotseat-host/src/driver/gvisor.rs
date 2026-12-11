//! The gVisor driver: each Seat is a `runsc` sandbox on Linux without KVM,
//! on the `systrap` platform, with no network at all.
//!
//! Each Seat runs an OCI bundle in its own directory: a `config.json` with
//! every namespace its own, a few capabilities, and the Seat's memory and
//! CPU as limits. Every Seat boots the one root file system, which no Seat
//! changes: gVisor overlays it (`--overlay2`), keeping what the Seat writes
//! in a file in its directory, which goes with it. Two of its directories
//! are bind-mounted into it, each holding one socket:
//!
//! - `control/` at `/run/hotseat-host`, only root's: the guest, root in the
//!   sandbox, listens there for the host (`guest.sock`). The Seat's apps run
//!   as the `seat` user, who can't reach, replace or connect to it.
//! - `egress/` at `/run/hotseat-egress`, root's but open to all: the host's
//!   egress proxy (`egress.sock`), the Seat's only way out. Every user can
//!   connect to it; none but root can remove it or add to the directory.
//!
//! The guest's own `/run/hotseat`, where the `seat` user's desktop sockets
//! go, stays in the sandbox's `/run`. A Seat with a profile gets the
//! profile's home bind-mounted at `/home/seat`.
//!
//! gVisor can't snapshot a Seat for a later resume, so this driver has no
//! pause.

use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use hotseat_proto::SeatSpec;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::driver::{
    DriverConfig, DriverKind, GUEST_PATH, GuestTransport, RunningSeat, SeatDir, SeatDriver,
    remove_all_blocking, stop_child, utf8,
};
use crate::network::{EgressGuard, EgressProxy, SystemUpstream};
use crate::profiles::{ProfileLease, Profiles};
use crate::{HostError, Result};

/// The `runsc` binary, found on `PATH`, unless configured.
pub const DEFAULT_BIN: &str = "runsc";
/// Where the Seat's control directory appears inside it.
pub const GUEST_CONTROL_DIR: &str = "/run/hotseat-host";
/// Where the Seat's egress directory appears inside it.
pub const GUEST_EGRESS_DIR: &str = "/run/hotseat-egress";
/// What tells the guest it runs in gVisor, which it reads to start the
/// browser without a sandbox of its own (`hotseat-guest`).
const SANDBOX_ENV: &str = "HOTSEAT_SANDBOX=gvisor";
/// Where a profile's home goes inside the Seat.
const SEAT_HOME: &str = "/home/seat";
/// The directory bind-mounted at [`GUEST_CONTROL_DIR`].
const CONTROL_DIR: &str = "control";
/// The directory bind-mounted at [`GUEST_EGRESS_DIR`].
const EGRESS_DIR: &str = "egress";
/// `runsc`'s state for the Seat's container.
const STATE_DIR: &str = "state";
/// The OCI configuration in the bundle.
const CONFIG_NAME: &str = "config.json";
/// The guest's socket in [`CONTROL_DIR`].
const GUEST_SOCKET: &str = "guest.sock";
/// The egress proxy's socket in [`EGRESS_DIR`].
const EGRESS_SOCKET: &str = "egress.sock";
/// The scheduling period CPU quotas are counted in, in microseconds.
const CPU_PERIOD_US: u64 = 100_000;
/// The longest container id.
const MAX_CONTAINER_ID_LEN: usize = 64;
/// What the guest may do as root inside the sandbox: run apps as the `seat`
/// user, own its sockets and signal its apps. Apps lose them all.
const CAPABILITIES: [&str; 6] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FOWNER",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
];

/// What the gVisor driver boots Seats with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GvisorConfig {
    /// The `runsc` binary.
    pub runsc_bin: PathBuf,
    /// The root file system directory.
    pub rootfs: PathBuf,
    /// Where persistent profiles live.
    pub data_dir: PathBuf,
}

impl GvisorConfig {
    /// The gVisor part of `config`.
    #[must_use]
    pub fn new(config: &DriverConfig) -> Self {
        Self {
            runsc_bin: config.runsc_bin.clone(),
            rootfs: config.rootfs.clone(),
            data_dir: config.data_dir.clone(),
        }
    }
}

/// Runs Seats in gVisor sandboxes.
#[derive(Debug)]
pub struct GvisorDriver {
    config: GvisorConfig,
    profiles: Profiles,
}

impl GvisorDriver {
    /// A driver running the root file system directory `config.rootfs`,
    /// which holds the guest at [`GUEST_PATH`].
    ///
    /// # Errors
    ///
    /// [`HostError::Driver`] when the root file system has no guest, or
    /// [`HostError::Io`] when the data directory has no absolute path.
    pub fn new(mut config: GvisorConfig) -> Result<Self> {
        if !config
            .rootfs
            .join(GUEST_PATH.trim_start_matches('/'))
            .is_file()
        {
            return Err(HostError::Driver(format!(
                "{} is not a Seat root file system: it has no {GUEST_PATH}; build one with \
                 image/rootfs/build.sh --format=dir and pass --rootfs",
                config.rootfs.display()
            )));
        }
        config.rootfs = config.rootfs.canonicalize()?;
        // A bind mount's source must be absolute.
        config.data_dir = std::path::absolute(&config.data_dir)?;
        let profiles = Profiles::new(&config.data_dir);
        Ok(Self { config, profiles })
    }
}

#[async_trait]
impl SeatDriver for GvisorDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Gvisor
    }

    fn supports_snapshots(&self) -> bool {
        false
    }

    fn supports_egress(&self) -> bool {
        true
    }

    async fn create(
        &self,
        spec: &SeatSpec,
        egress: &Arc<EgressGuard>,
    ) -> Result<Box<dyn RunningSeat>> {
        // Deleted with everything in it if the Seat doesn't start.
        let dir = SeatDir::create()?;
        let id = dir.name().to_owned();
        if !is_container_id(&id) {
            return Err(HostError::Driver(format!("{id:?} is no container id")));
        }
        let lease = spec
            .profile
            .as_ref()
            .map(|profile| self.profiles.acquire(profile.as_str()))
            .transpose()?;
        let home = lease.as_ref().map(ProfileLease::home_dir).transpose()?;
        let flags = runsc_flags(dir.path())?;
        let control = dir.path().join(CONTROL_DIR);
        let egress_dir = dir.path().join(EGRESS_DIR);
        let state = dir.path().join(STATE_DIR);
        for (path, mode) in [(&control, 0o700), (&egress_dir, 0o755), (&state, 0o700)] {
            std::fs::DirBuilder::new().mode(mode).create(path)?;
            // Exactly so, whatever the host's umask.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        }
        let proxy = EgressProxy::start(
            &egress_dir.join(EGRESS_SOCKET),
            Arc::clone(egress),
            Arc::new(SystemUpstream),
        )?;
        let config = build_oci_spec(
            spec,
            &self.config.rootfs,
            &control,
            &egress_dir,
            home.as_deref(),
        )?;
        std::fs::write(dir.path().join(CONFIG_NAME), config.to_string())?;
        let child = Command::new(&self.config.runsc_bin)
            .arg("--root")
            .arg(&state)
            .args(flags)
            .arg("run")
            .arg("--bundle")
            .arg(dir.path())
            .arg(&id)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                HostError::Driver(format!(
                    "couldn't start {}: {error}",
                    self.config.runsc_bin.display()
                ))
            })?;
        Ok(Box::new(GvisorSeat {
            runsc: self.config.runsc_bin.clone(),
            state,
            id,
            child: Mutex::new(child),
            transport: GuestTransport::Unix(control.join(GUEST_SOCKET)),
            deleted: false,
            _lease: lease,
            _proxy: proxy,
            dir,
        }))
    }

    async fn restore(
        &self,
        _snapshot: &Path,
        _spec: &SeatSpec,
        _egress: &Arc<EgressGuard>,
        _lease: &mut Option<ProfileLease>,
    ) -> Result<Box<dyn RunningSeat>> {
        Err(HostError::SnapshotsUnsupported(DriverKind::Gvisor))
    }
}

/// `runsc`'s flags for the Seat whose directory is `dir`: the `systrap`
/// platform, which needs no KVM; no network, not even one of gVisor's own;
/// Unix sockets across the sandbox's edge, which are how the host and the
/// guest meet, and how the guest reaches its egress proxy; and an overlay
/// on the shared root file system that keeps the Seat's writes in a file
/// in `dir`, never in the shared tree, which may well be root's.
///
/// # Errors
///
/// [`HostError::Driver`] for a `dir` `runsc` can't take: relative, not
/// UTF-8, or containing `:` or `,`, which `--overlay2` splits on.
fn runsc_flags(dir: &Path) -> Result<[String; 4]> {
    if !dir.is_absolute() {
        return Err(HostError::Driver(format!(
            "runsc can't keep a Seat's writes in {}, as its path is not absolute; set TMPDIR to \
             an absolute directory",
            dir.display()
        )));
    }
    let dir = utf8(dir)?;
    if dir.contains([':', ',']) {
        return Err(HostError::Driver(format!(
            "runsc can't keep a Seat's writes in {dir}, as its path has ':' or ','; set TMPDIR \
             to another directory"
        )));
    }
    Ok([
        "--platform=systrap".to_owned(),
        "--network=none".to_owned(),
        "--host-uds=all".to_owned(),
        format!("--overlay2=root:dir={dir}"),
    ])
}

/// Whether `id` is a container id `runsc` takes, and safe as one argument:
/// a letter or digit, then letters, digits, `_`, `.` or `-`.
fn is_container_id(id: &str) -> bool {
    id.len() <= MAX_CONTAINER_ID_LEN
        && id
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// A Seat's OCI `config.json`: the guest as root in its own namespaces, on
/// `rootfs`, the shared root file system, which `runsc` overlays, with the
/// host's `control` directory at [`GUEST_CONTROL_DIR`], its `egress`
/// directory at [`GUEST_EGRESS_DIR`] and, with a profile, its `home` at
/// `/home/seat`.
fn build_oci_spec(
    spec: &SeatSpec,
    rootfs: &Path,
    control: &Path,
    egress: &Path,
    home: Option<&Path>,
) -> Result<Value> {
    let mut mounts = vec![
        json!({ "destination": "/proc", "type": "proc", "source": "proc" }),
        json!({
            "destination": "/dev",
            "type": "tmpfs",
            "source": "tmpfs",
            "options": ["nosuid", "strictatime", "mode=755", "size=65536k"],
        }),
        json!({
            "destination": "/dev/pts",
            "type": "devpts",
            "source": "devpts",
            "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"],
        }),
        json!({
            "destination": "/dev/shm",
            "type": "tmpfs",
            "source": "shm",
            "options": ["nosuid", "noexec", "nodev", "mode=1777"],
        }),
        json!({
            "destination": "/sys",
            "type": "sysfs",
            "source": "sysfs",
            "options": ["nosuid", "noexec", "nodev", "ro"],
        }),
        json!({
            "destination": "/tmp",
            "type": "tmpfs",
            "source": "tmpfs",
            "options": ["nosuid", "nodev", "mode=1777"],
        }),
        // Mounted before the host's directories, so the guest, finding
        // `/run` mounted, never hides them under a new one. The guest's own
        // `/run/hotseat` is made in it, for the `seat` user.
        json!({
            "destination": "/run",
            "type": "tmpfs",
            "source": "tmpfs",
            "options": ["nosuid", "nodev", "mode=755"],
        }),
        bind(GUEST_CONTROL_DIR, control)?,
        bind(GUEST_EGRESS_DIR, egress)?,
    ];
    if let Some(home) = home {
        mounts.push(bind(SEAT_HOME, home)?);
    }
    let memory_bytes = u64::from(spec.resources.memory_mb) * 1024 * 1024;
    let cpu_quota = u64::from(spec.resources.vcpus) * CPU_PERIOD_US;
    Ok(json!({
        "ociVersion": "1.0.2",
        "hostname": "seat",
        // Writable in the sandbox, as `runsc` overlays only a writable
        // root; the shared tree itself is never written.
        "root": { "path": utf8(rootfs)?, "readonly": false },
        "process": {
            "terminal": false,
            "user": { "uid": 0, "gid": 0 },
            "args": [
                GUEST_PATH,
                "--socket",
                format!("{GUEST_CONTROL_DIR}/{GUEST_SOCKET}"),
                // The guest's apps reach the host's egress proxy through it.
                "--egress-socket",
                format!("{GUEST_EGRESS_DIR}/{EGRESS_SOCKET}"),
            ],
            "env": ["PATH=/usr/sbin:/usr/bin:/sbin:/bin", SANDBOX_ENV],
            "cwd": "/",
            "capabilities": {
                "bounding": CAPABILITIES,
                "effective": CAPABILITIES,
                "permitted": CAPABILITIES,
            },
            "noNewPrivileges": true,
        },
        "mounts": mounts,
        "linux": {
            "namespaces": [
                { "type": "pid" },
                { "type": "ipc" },
                { "type": "uts" },
                { "type": "mount" },
                { "type": "network" },
            ],
            "resources": {
                "memory": { "limit": memory_bytes },
                "cpu": { "quota": cpu_quota, "period": CPU_PERIOD_US },
            },
            "maskedPaths": [
                "/proc/kcore",
                "/proc/keys",
                "/proc/timer_list",
                "/sys/firmware",
            ],
            "readonlyPaths": ["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys"],
        },
    }))
}

/// A read-write bind mount of the host's `source` at `destination`.
fn bind(destination: &str, source: &Path) -> Result<Value> {
    Ok(json!({
        "destination": destination,
        "type": "bind",
        "source": utf8(source)?,
        "options": ["rbind", "rw", "nosuid", "nodev"],
    }))
}

/// One Seat's sandbox.
#[derive(Debug)]
struct GvisorSeat {
    runsc: PathBuf,
    state: PathBuf,
    id: String,
    /// `runsc run`, which lives as long as the sandbox.
    child: Mutex<Child>,
    transport: GuestTransport,
    /// Whether `runsc delete` already ran.
    deleted: bool,
    _lease: Option<ProfileLease>,
    _proxy: EgressProxy,
    dir: SeatDir,
}

impl GvisorSeat {
    fn delete_command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.runsc);
        command
            .arg("--root")
            .arg(&self.state)
            .args(["delete", "--force"])
            .arg(&self.id)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }
}

/// A Seat dropped without being destroyed, such as one whose start was
/// cancelled, still goes: its sandbox is deleted, then its proxy stopped,
/// its profile released and its directory deleted, as the fields drop.
impl Drop for GvisorSeat {
    fn drop(&mut self) {
        if self.deleted {
            return;
        }
        let _ = self.child.get_mut().start_kill();
        // Blocking, but only for a Seat that never got destroyed: the
        // sandbox must go before its directory does.
        if let Err(error) = self.delete_command().output() {
            tracing::warn!(%error, container = self.id, "deleting a gVisor sandbox failed");
        }
    }
}

#[async_trait]
impl RunningSeat for GvisorSeat {
    fn transport(&self) -> &GuestTransport {
        &self.transport
    }

    async fn pause(&self, _target: &Path) -> Result<()> {
        Err(HostError::SnapshotsUnsupported(DriverKind::Gvisor))
    }

    async fn destroy(mut self: Box<Self>) -> Result<()> {
        let deleted = Command::from(self.delete_command())
            .kill_on_drop(true)
            .output()
            .await;
        self.deleted = true;
        let stopped = stop_child(self.child.get_mut()).await;
        // Deleted off the async worker even when the sandbox couldn't be.
        let removed = remove_all_blocking(self.dir.path().to_path_buf()).await;
        let deleted = deleted?;
        if !deleted.status.success() {
            return Err(HostError::Driver(format!(
                "runsc couldn't delete the Seat's sandbox: {}",
                String::from_utf8_lossy(&deleted.stderr).trim()
            )));
        }
        stopped?;
        removed?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use hotseat_proto::Resources;

    use super::*;
    use crate::network::EgressRules;

    /// The `config.json` of the Seat `s1`, with `home`.
    fn seat_config(spec: &SeatSpec, home: Option<&Path>) -> Value {
        build_oci_spec(
            spec,
            Path::new("/images/rootfs"),
            Path::new("/seats/s1/control"),
            Path::new("/seats/s1/egress"),
            home,
        )
        .expect("builds")
    }

    fn mount<'a>(config: &'a Value, destination: &str) -> Option<&'a Value> {
        config["mounts"]
            .as_array()
            .expect("mounts")
            .iter()
            .find(|mount| mount["destination"] == destination)
    }

    #[test]
    fn the_sandbox_is_isolated_and_limited() {
        let spec = SeatSpec {
            resources: Resources {
                vcpus: 3,
                ..Resources::default()
            },
            ..SeatSpec::default()
        };
        let config = seat_config(&spec, None);
        let namespaces: Vec<&str> = config["linux"]["namespaces"]
            .as_array()
            .expect("namespaces")
            .iter()
            .map(|namespace| namespace["type"].as_str().expect("a type"))
            .collect();
        assert_eq!(namespaces, ["pid", "ipc", "uts", "mount", "network"]);
        assert!(
            config["linux"]["namespaces"]
                .as_array()
                .expect("namespaces")
                .iter()
                .all(|namespace| namespace.get("path").is_none()),
            "no namespace is joined from the host"
        );
        assert_eq!(
            config["linux"]["resources"],
            json!({
                "memory": { "limit": 2_147_483_648_u64 },
                "cpu": { "quota": 300_000, "period": 100_000 },
            })
        );
        assert_eq!(config["process"]["noNewPrivileges"], json!(true));
        let capabilities = &config["process"]["capabilities"]["bounding"];
        for dangerous in [
            "CAP_SYS_ADMIN",
            "CAP_NET_ADMIN",
            "CAP_NET_RAW",
            "CAP_SYS_PTRACE",
        ] {
            assert!(
                !capabilities
                    .as_array()
                    .expect("capabilities")
                    .contains(&json!(dangerous)),
                "{dangerous}"
            );
        }
        assert_eq!(
            config["process"]["args"],
            json!([
                "/sbin/hotseat-guest",
                "--socket",
                "/run/hotseat-host/guest.sock",
                "--egress-socket",
                "/run/hotseat-egress/egress.sock"
            ])
        );
        assert!(
            config["process"]["env"]
                .as_array()
                .expect("env")
                .contains(&json!("HOTSEAT_SANDBOX=gvisor"))
        );
        for (destination, source) in [
            ("/run/hotseat-host", "/seats/s1/control"),
            ("/run/hotseat-egress", "/seats/s1/egress"),
        ] {
            assert_eq!(
                mount(&config, destination),
                Some(&json!({
                    "destination": destination,
                    "type": "bind",
                    "source": source,
                    "options": ["rbind", "rw", "nosuid", "nodev"],
                })),
                "{destination}"
            );
        }
        assert!(
            mount(&config, "/run/hotseat").is_none(),
            "the seat user's own sockets stay in the sandbox"
        );
        let destinations: Vec<&Value> = config["mounts"]
            .as_array()
            .expect("mounts")
            .iter()
            .map(|mount| &mount["destination"])
            .collect();
        let position = |path: &str| destinations.iter().position(|&d| d == path);
        assert!(
            position("/run") < position("/run/hotseat-host")
                && position("/run") < position("/run/hotseat-egress"),
            "/run is mounted before the host's directories"
        );
        assert!(mount(&config, "/home/seat").is_none());
    }

    #[test]
    fn a_profile_is_bind_mounted_as_home() {
        let config = seat_config(
            &SeatSpec::default(),
            Some(Path::new("/data/profiles/work/home")),
        );
        assert_eq!(
            mount(&config, "/home/seat").map(|mount| &mount["source"]),
            Some(&json!("/data/profiles/work/home"))
        );
    }

    #[test]
    fn container_ids_are_one_safe_argument() {
        for id in ["hotseat-0123456789abcdef", "a", "A.b_c-d"] {
            assert!(is_container_id(id), "{id}");
        }
        for id in ["", "-rm", ".x", "a b", "a/b", "a;b", "é", &"a".repeat(65)] {
            assert!(!is_container_id(id), "{id:?}");
        }
    }

    #[test]
    fn a_seat_directory_runsc_cant_overlay_into_is_refused() {
        for bad in [
            Path::new("/tmp/a:b/hotseat-0123456789abcdef"),
            Path::new("/tmp/a,b/hotseat-0123456789abcdef"),
        ] {
            assert!(matches!(
                runsc_flags(bad),
                Err(HostError::Driver(message)) if message.contains("':' or ','")
            ));
        }
        assert!(matches!(
            runsc_flags(Path::new("relative/hotseat-0123456789abcdef")),
            Err(HostError::Driver(message)) if message.contains("not absolute")
        ));
    }

    /// A stand-in `runsc` that logs its arguments; `run` waits as a
    /// sandbox does.
    struct MockRunsc {
        dir: PathBuf,
        config: GvisorConfig,
        log: PathBuf,
    }

    impl MockRunsc {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hs-runsc-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let rootfs = dir.join("rootfs");
            std::fs::create_dir_all(rootfs.join("sbin")).expect("mkdir");
            std::fs::write(rootfs.join("sbin/hotseat-guest"), "guest").expect("writes");
            let log = dir.join("runsc.log");
            let runsc = dir.join("runsc");
            std::fs::write(
                &runsc,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncase \" $* \" in *\" run \"*) exec \
                     sleep 60 ;; esac\n",
                    log.display()
                ),
            )
            .expect("writes");
            std::fs::set_permissions(&runsc, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
            let config = GvisorConfig {
                runsc_bin: runsc,
                rootfs,
                data_dir: dir.join("data"),
            };
            Self { dir, config, log }
        }

        async fn calls(&self, count: usize) -> Vec<String> {
            for _ in 0..500 {
                let calls: Vec<String> = std::fs::read_to_string(&self.log)
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_owned)
                    .collect();
                if calls.len() >= count {
                    return calls;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("runsc wasn't called {count} times");
        }
    }

    impl Drop for MockRunsc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn deny() -> Arc<EgressGuard> {
        Arc::new(EgressGuard::new(EgressRules::deny()))
    }

    #[tokio::test]
    async fn a_sandbox_runs_without_a_network_and_is_deleted() {
        let mock = MockRunsc::new();
        let driver = GvisorDriver::new(mock.config.clone()).expect("a driver");
        let spec = SeatSpec {
            profile: Some("work".parse().expect("a name")),
            ..SeatSpec::default()
        };
        let seat = driver.create(&spec, &deny()).await.expect("starts");
        let GuestTransport::Unix(socket) = seat.transport().clone() else {
            panic!("a Unix socket");
        };
        let control = socket.parent().expect("control").to_owned();
        let bundle = control.parent().expect("bundle").to_owned();
        let id = bundle
            .file_name()
            .and_then(|name| name.to_str())
            .expect("a name")
            .to_owned();
        assert_eq!(control, bundle.join("control"));
        assert_eq!(socket.file_name(), Some("guest.sock".as_ref()));
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .expect("exists")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&control), 0o700, "only root reaches the guest");
        let egress = bundle.join("egress");
        assert_eq!(mode(&egress), 0o755, "no one but root adds to it");
        assert_eq!(mode(&egress.join("egress.sock")), 0o666, "all may connect");
        let config: Value =
            serde_json::from_slice(&std::fs::read(bundle.join("config.json")).expect("reads"))
                .expect("JSON");
        // Every Seat boots the shared root file system, writable only
        // through runsc's overlay; none has a copy.
        let rootfs = mock.config.rootfs.canonicalize().expect("rootfs");
        assert_eq!(
            config["root"],
            json!({ "path": rootfs.to_str(), "readonly": false })
        );
        assert!(!bundle.join("rootfs").exists());
        let home = mock.config.data_dir.join("profiles/work/home");
        assert_eq!(
            mount(&config, "/home/seat").map(|mount| &mount["source"]),
            Some(&json!(home.to_str()))
        );
        for (destination, source) in [
            ("/run/hotseat-host", &control),
            ("/run/hotseat-egress", &egress),
        ] {
            assert_eq!(
                mount(&config, destination).map(|mount| &mount["source"]),
                Some(&json!(source.to_str())),
                "{destination}"
            );
        }
        assert!(matches!(
            driver.create(&spec, &deny()).await.err(),
            Some(HostError::ProfileInUse(_))
        ));

        let [run_call] = mock.calls(1).await.try_into().expect("one call");
        assert_eq!(
            run_call,
            format!(
                "--root {} --platform=systrap --network=none --host-uds=all \
                 --overlay2=root:dir={} run --bundle {} {id}",
                bundle.join("state").display(),
                bundle.display(),
                bundle.display()
            )
        );

        seat.destroy().await.expect("destroys");
        let calls = mock.calls(2).await;
        assert_eq!(
            calls.get(1),
            Some(&format!(
                "--root {} delete --force {id}",
                bundle.join("state").display()
            ))
        );
        assert!(!bundle.exists());
        drop(
            Profiles::new(&mock.config.data_dir)
                .acquire("work")
                .expect("released"),
        );
    }

    #[tokio::test]
    async fn a_seat_dropped_unfinished_is_deleted_too() {
        let mock = MockRunsc::new();
        let driver = GvisorDriver::new(mock.config.clone()).expect("a driver");
        let seat = driver
            .create(&SeatSpec::default(), &deny())
            .await
            .expect("starts");
        let GuestTransport::Unix(socket) = seat.transport().clone() else {
            panic!("a Unix socket");
        };
        let bundle = socket
            .parent()
            .and_then(Path::parent)
            .expect("bundle")
            .to_owned();
        mock.calls(1).await;
        drop(seat);
        let calls = mock.calls(2).await;
        assert!(calls[1].contains("delete --force hotseat-"), "{calls:?}");
        assert!(!bundle.exists());
    }

    #[tokio::test]
    async fn a_relative_data_directory_mounts_an_absolute_home() {
        let mut mock = MockRunsc::new();
        let depth = std::env::current_dir()
            .expect("a current directory")
            .components()
            .count()
            - 1;
        let mut data: PathBuf = std::iter::repeat_n("..", depth).collect();
        data.push(mock.dir.join("data").strip_prefix("/").expect("absolute"));
        mock.config.data_dir = data;
        let driver = GvisorDriver::new(mock.config.clone()).expect("a driver");
        let spec = SeatSpec {
            profile: Some("work".parse().expect("a name")),
            ..SeatSpec::default()
        };
        let seat = driver.create(&spec, &deny()).await.expect("starts");
        let GuestTransport::Unix(socket) = seat.transport().clone() else {
            panic!("a Unix socket");
        };
        let bundle = socket
            .parent()
            .and_then(Path::parent)
            .expect("bundle")
            .to_owned();
        let config: Value =
            serde_json::from_slice(&std::fs::read(bundle.join("config.json")).expect("reads"))
                .expect("JSON");
        let source = mount(&config, "/home/seat")
            .and_then(|mount| mount["source"].as_str())
            .expect("a home");
        assert!(Path::new(source).is_absolute(), "{source}");
        assert!(Path::new(source).is_dir(), "{source}");
        seat.destroy().await.expect("destroys");
    }

    #[test]
    fn a_root_file_system_without_a_guest_is_refused() {
        let config = GvisorConfig {
            runsc_bin: PathBuf::from(DEFAULT_BIN),
            rootfs: PathBuf::from("/nonexistent"),
            data_dir: PathBuf::from("/nonexistent"),
        };
        assert!(matches!(
            GvisorDriver::new(config),
            Err(HostError::Driver(message)) if message.contains("--rootfs")
        ));
    }

    #[tokio::test]
    async fn two_seats_share_the_rootfs_with_distinct_overlay_directories() {
        let mock = MockRunsc::new();
        let driver = GvisorDriver::new(mock.config.clone()).expect("a driver");
        let first = driver
            .create(&SeatSpec::default(), &deny())
            .await
            .expect("first starts");
        let second = driver
            .create(&SeatSpec::default(), &deny())
            .await
            .expect("second starts");
        let bundle_of = |seat: &dyn RunningSeat| -> PathBuf {
            let GuestTransport::Unix(socket) = seat.transport().clone() else {
                panic!("a Unix socket");
            };
            socket
                .parent()
                .and_then(Path::parent)
                .expect("bundle")
                .to_owned()
        };
        let b1 = bundle_of(first.as_ref());
        let b2 = bundle_of(second.as_ref());
        assert_ne!(b1, b2);
        let calls = mock.calls(2).await;
        for bundle in [&b1, &b2] {
            let expected = format!("--overlay2=root:dir={}", bundle.display());
            assert!(
                calls.iter().any(|call| call.contains(&expected)),
                "expected {expected} in {calls:?}"
            );
        }
        let canonical_rootfs = mock.config.rootfs.canonicalize().expect("canonical rootfs");
        for bundle in [&b1, &b2] {
            let config: Value =
                serde_json::from_slice(&std::fs::read(bundle.join("config.json")).expect("reads"))
                    .expect("JSON");
            assert_eq!(
                config["root"]["path"],
                json!(canonical_rootfs.to_str()),
                "both Seats point at the shared rootfs"
            );
            assert_eq!(
                config["root"]["readonly"],
                json!(false),
                "runsc overlays only a writable OCI root"
            );
        }
        first.destroy().await.expect("first destroys");
        second.destroy().await.expect("second destroys");
    }

    /// Real `runsc` shared-root isolation check: boots two containers against
    /// one shared rootfs tree using [`runsc_flags`], mutates a file inside the
    /// first, and verifies both the shared tree and the second container stay
    /// untouched.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires runsc on PATH and HOTSEAT_TEST_ROOTFS pointing to a Linux rootfs tree"]
    fn real_runsc_isolates_writes_on_a_shared_rootfs() {
        let rootfs = PathBuf::from(
            std::env::var_os("HOTSEAT_TEST_ROOTFS")
                .expect("set HOTSEAT_TEST_ROOTFS to a Linux rootfs directory"),
        );
        let probe = rootfs.join("etc/hotseat-overlay-probe");
        let _ = std::fs::remove_file(&probe);
        let original = std::fs::read_to_string(rootfs.join("etc/hostname")).unwrap_or_default();

        let run = |command: &str| -> std::process::Output {
            let dir = SeatDir::create().expect("seat dir");
            let state = dir.path().join(STATE_DIR);
            let control = dir.path().join(CONTROL_DIR);
            let egress = dir.path().join(EGRESS_DIR);
            for path in [&state, &control, &egress] {
                std::fs::create_dir_all(path).expect("dir");
            }
            let flags = runsc_flags(dir.path()).expect("flags");
            let mut config = build_oci_spec(&SeatSpec::default(), &rootfs, &control, &egress, None)
                .expect("spec");
            config["process"]["args"] = json!(["/bin/sh", "-c", command]);
            std::fs::write(dir.path().join(CONFIG_NAME), config.to_string()).expect("writes spec");
            let output = std::process::Command::new(DEFAULT_BIN)
                .arg("--root")
                .arg(&state)
                .args(flags)
                .arg("run")
                .arg("--bundle")
                .arg(dir.path())
                .arg(dir.name())
                .output()
                .expect("runs runsc");
            let _ = std::process::Command::new(DEFAULT_BIN)
                .arg("--root")
                .arg(&state)
                .args(["delete", "--force", dir.name()])
                .output();
            output
        };

        let first = run(
            "echo mutated > /etc/hostname && echo leaked > /etc/hotseat-overlay-probe && cat /etc/hostname",
        );
        assert!(
            first.status.success(),
            "first container failed: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&first.stdout).trim(), "mutated");
        assert!(!probe.exists(), "shared rootfs must not receive writes");
        assert_eq!(
            std::fs::read_to_string(rootfs.join("etc/hostname")).unwrap_or_default(),
            original
        );

        let second = run("test ! -e /etc/hotseat-overlay-probe && cat /etc/hostname");
        assert!(
            second.status.success(),
            "second container saw leaked state: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&second.stdout), original);
    }
}
