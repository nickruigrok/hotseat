//! `hotseat-guest`: PID 1 inside every Seat, one static binary. Under
//! libkrun, whose own init is PID 1, it is that init's one child, and sets
//! the VM up just the same.
//!
//! It runs on three threads:
//!
//! 1. Compositor, desktop shell and takeover arbiter, on a synchronous
//!    `poll` loop (`wayland-server` is `!Send` and needs steady frame
//!    pacing).
//! 2. Video and audio encoder, fed by a bounded channel of two frames, so a
//!    slow link drops stale frames instead of building lag.
//! 3. Control I/O on a `current_thread` Tokio runtime: the host transport.
//!
//! Only `epoll`, never `io_uring`: gVisor blocks `io_uring`.

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    guest::main()
}

#[cfg(not(unix))]
fn main() -> std::process::ExitCode {
    // A Seat is a Linux guest; other targets only build the library.
    std::process::ExitCode::FAILURE
}

#[cfg(unix)]
mod guest {
    use std::ffi::{CStr, OsStr, OsString};
    use std::path::PathBuf;
    use std::process::ExitCode;

    use clap::{Parser, Subcommand};
    use hotseat_guest::apps;
    use hotseat_guest::cdp::DEFAULT_CDP_PORT;
    use hotseat_guest::control::{self, Endpoint, GuestConfig};
    use hotseat_guest::egress::Upstream;
    use hotseat_guest::init::{SeatUser, seat_home};
    use hotseat_guest::wayland::MAX_SCREEN_SIDE;
    use hotseat_guest::xwayland::{DEFAULT_BINARY, DEFAULT_SOCKET_DIR, XWaylandConfig};
    use hotseat_proto::Viewport;

    /// The browser's arguments before the page: draw on Wayland, in
    /// software, as a Seat has no GPU, scroll as the viewer's touchpad or
    /// wheel does with no easing of its own on top, and open straight to
    /// the page, with no first-run dialogs.
    const BROWSER_ARGS: &[&str] = &[
        "--ozone-platform=wayland",
        "--disable-gpu",
        "--disable-smooth-scrolling",
        "--no-first-run",
        "--no-default-browser-check",
        // A browser stopped mid-run starts without offering its last tabs.
        "--hide-crash-restore-bubble",
        "--disable-session-crashed-bubble",
    ];
    /// Names the sandbox the host runs the Seat in, when it isn't
    /// Firecracker: `gvisor` or `libkrun`.
    const SANDBOX_ENV: &str = "HOTSEAT_SANDBOX";
    /// The sandbox that runs the guest in gVisor without nested namespaces.
    const GVISOR: &str = "gvisor";
    /// The sandbox that boots the guest under its own init.
    const LIBKRUN: &str = "libkrun";
    /// The sandboxes where the browser's own sandbox can't start: gVisor,
    /// which is the sandbox and lacks the kernel features it needs, and
    /// libkrun, whose kernel ships with libkrun and whose root file system,
    /// shared by an unprivileged user on the host, keeps no setuid helper.
    /// Both have a small `/dev/shm`.
    const UNSANDBOXED_BROWSER: &[&str] = &[GVISOR, LIBKRUN];
    /// The browser's arguments in those: `--test-type` keeps it from
    /// warning on every page that it runs without its sandbox, which the
    /// Seat's own isolation stands in for.
    const UNSANDBOXED_BROWSER_ARGS: &[&str] =
        &["--no-sandbox", "--disable-dev-shm-usage", "--test-type"];

    /// The browser's arguments in the sandbox named by [`SANDBOX_ENV`].
    fn browser_args(sandbox: Option<&OsStr>) -> Vec<OsString> {
        let unsandboxed =
            sandbox.is_some_and(|sandbox| UNSANDBOXED_BROWSER.iter().any(|name| sandbox == *name));
        BROWSER_ARGS
            .iter()
            .chain(if unsandboxed {
                UNSANDBOXED_BROWSER_ARGS
            } else {
                &[]
            })
            .map(OsString::from)
            .collect()
    }

    /// Whether the guest sets the VM up: as its init, or as the one child
    /// of libkrun's.
    fn sets_up_vm(pid1: bool, sandbox: Option<&OsStr>) -> bool {
        pid1 || sandbox == Some(OsStr::new(LIBKRUN))
    }

    /// Whether the guest runs in a microVM (Firecracker or libkrun), where
    /// it owns a Linux kernel and runs desktop apps in the app container
    /// rather than under gVisor's fixed `noNewPrivileges` sandbox.
    fn is_microvm(pid1: bool, sandbox: Option<&OsStr>) -> bool {
        sets_up_vm(pid1, sandbox) && sandbox != Some(OsStr::new(GVISOR))
    }

    /// PID 1 inside a Seat: the desktop, its stream and the link to the
    /// host.
    #[derive(Debug, Parser)]
    #[command(version, args_conflicts_with_subcommands = true)]
    struct Args {
        /// A built-in app to run on the Seat's desktop instead.
        #[command(subcommand)]
        app: Option<App>,
        /// Listen for the host on this Unix socket.
        #[arg(long)]
        socket: Option<PathBuf>,
        // The conflict sits on the Linux-only argument: on other targets
        // there is no `vsock_port` to conflict with, and clap panics.
        /// Listen for the host on this vsock port.
        #[cfg(target_os = "linux")]
        #[arg(long, conflicts_with = "socket")]
        vsock_port: Option<u32>,
        /// Send the apps' traffic to the host's egress proxy on this Unix
        /// socket. Without one, the Seat has no way out.
        #[arg(long)]
        egress_socket: Option<PathBuf>,
        /// Send the apps' traffic to the host's egress proxy on this vsock
        /// port of the host.
        #[cfg(target_os = "linux")]
        #[arg(long, conflicts_with = "egress_socket")]
        egress_vsock_port: Option<u32>,
        /// Screen width until the host configures the Seat.
        #[arg(
            long,
            default_value_t = Viewport::default().width,
            value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_SCREEN_SIDE)),
        )]
        width: u16,
        /// Screen height until the host configures the Seat.
        #[arg(
            long,
            default_value_t = Viewport::default().height,
            value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_SCREEN_SIDE)),
        )]
        height: u16,
        /// Where the Wayland and audio sockets go.
        #[arg(long, default_value = "/run/hotseat")]
        runtime_dir: PathBuf,
        /// The browser `launch` starts.
        #[arg(long, default_value = "chromium")]
        browser: OsString,
        /// The X server started for X11 apps when the first connects.
        #[arg(long, default_value = DEFAULT_BINARY)]
        xwayland: OsString,
        /// Where the X11 display's socket goes.
        #[arg(long, default_value = DEFAULT_SOCKET_DIR)]
        x11_dir: PathBuf,
        /// The `dbus-daemon` that runs the apps' session bus, which carries
        /// their accessibility trees too.
        #[arg(long, default_value = "dbus-daemon")]
        dbus_daemon: OsString,
        /// Where files put on the Seat go; by default the apps' home.
        #[arg(long)]
        files_dir: Option<PathBuf>,
        /// The browser's remote debugging port, on the Seat's loopback.
        #[arg(long, default_value_t = DEFAULT_CDP_PORT)]
        cdp_port: u16,
    }

    /// The built-in apps, each run as the apps' user on the desktop, the
    /// apps' `xdg-open`, and the app container's init, which the guest
    /// starts itself.
    #[derive(Debug, Subcommand)]
    enum App {
        /// Appearance, desktop and system settings.
        Settings,
        /// Browse and manage files.
        Files {
            /// The folder to open at; by default the files folder.
            #[arg(long)]
            dir: Option<PathBuf>,
            /// Open at the Trash.
            #[arg(long, conflicts_with = "dir")]
            trash: bool,
        },
        /// Views a picture and the others in its folder, or waits for one
        /// dropped on it.
        Image {
            /// The picture.
            #[arg(allow_hyphen_values = true)]
            path: Option<PathBuf>,
        },
        /// Edits a text file, or a new untitled one.
        Edit {
            /// The file; one not there yet is made when saved.
            #[arg(allow_hyphen_values = true)]
            path: Option<PathBuf>,
        },
        /// Shows a file at a glance, as `Space` does in Files.
        Preview {
            /// The file.
            #[arg(allow_hyphen_values = true)]
            path: PathBuf,
        },
        /// The processor, memory, disk and processes.
        Monitor,
        /// Opens a file with its default app, a folder in Files, or an
        /// `http` or `https` address in the Seat's browser: the apps'
        /// `xdg-open`.
        Open {
            /// The path, relative to the working directory, its local
            /// `file:` URI, or the address; a name starting with `-` is a
            /// file's too.
            #[arg(allow_hyphen_values = true)]
            target: OsString,
        },
        /// Extracts an archive beside itself, as double-clicking it does.
        Extract {
            /// The archive.
            #[arg(allow_hyphen_values = true)]
            path: PathBuf,
        },
        /// Shows a Debian package and installs it, as double-clicking it
        /// does.
        Install {
            /// The package file (`.deb`).
            #[arg(allow_hyphen_values = true)]
            path: PathBuf,
        },
        /// Uninstalls the package an app the app container's root installed
        /// came in, or sweeps a personal app's data folders, as deleting the
        /// app from the Trash does.
        Uninstall {
            /// The app's desktop file id.
            #[arg(allow_hyphen_values = true)]
            id: String,
            /// Its entry, as the app container sees it; omitted for a
            /// personal entry (or orphaned hiding entry cleanup).
            #[arg(allow_hyphen_values = true)]
            entry: Option<PathBuf>,
        },
        /// The app container's init (`hotseat_guest::contain`).
        #[command(name = hotseat_guest::contain::APP_HOST, hide = true)]
        Container,
    }

    impl App {
        /// What the process is called while it runs the app, as Activity
        /// Monitor lists it: at most 15 bytes, the kernel's limit.
        const fn process_name(&self) -> &'static CStr {
            match self {
                Self::Settings => c"settings",
                Self::Files { .. } => c"files",
                Self::Image { .. } => c"image-viewer",
                Self::Edit { .. } => c"text-editor",
                Self::Preview { .. } => c"quick-look",
                Self::Monitor => c"activity",
                Self::Open { .. } => c"open",
                Self::Extract { .. } => c"archive",
                Self::Install { .. } => c"installer",
                Self::Uninstall { .. } => c"uninstaller",
                Self::Container => c"hotseat-init",
            }
        }
    }

    /// `path` from the working directory, as an app opened from a
    /// terminal is given it.
    fn absolute(path: PathBuf) -> PathBuf {
        std::path::absolute(&path).unwrap_or(path)
    }

    /// How a built-in app's run ends the process.
    fn app_exit(name: &str, result: Result<(), impl std::fmt::Display>) -> ExitCode {
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!(%error, "{name} stopped");
                ExitCode::FAILURE
            }
        }
    }

    pub(super) fn main() -> ExitCode {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_target(false)
            .init();
        let args = Args::parse();
        if let Some(app) = &args.app {
            hotseat_guest::init::name_process(app.process_name());
        }
        match args.app {
            Some(App::Settings) => return app_exit("Settings", hotseat_guest::settings::run()),
            Some(App::Files { dir, trash }) => {
                return app_exit("Files", hotseat_guest::files_app::run(dir, trash));
            }
            Some(App::Image { path }) => {
                return app_exit(
                    "Image Viewer",
                    hotseat_guest::image_app::run(path.map(absolute).as_deref()),
                );
            }
            Some(App::Edit { path }) => {
                return app_exit(
                    "Text Editor",
                    hotseat_guest::editor_app::run(path.map(absolute)),
                );
            }
            Some(App::Preview { path }) => {
                return app_exit(
                    "Quick Look",
                    hotseat_guest::preview_app::run(absolute(path)),
                );
            }
            Some(App::Monitor) => {
                return app_exit("Activity Monitor", hotseat_guest::monitor_app::run());
            }
            Some(App::Open { target }) => {
                return app_exit("open", hotseat_guest::open::run(&target));
            }
            Some(App::Extract { path }) => {
                return app_exit(
                    "Archive Extractor",
                    hotseat_guest::extract_app::run(&absolute(path)),
                );
            }
            Some(App::Install { path }) => {
                return app_exit(
                    "Package Installer",
                    hotseat_guest::install_app::run(&absolute(path)),
                );
            }
            Some(App::Uninstall { id, entry }) => {
                return app_exit(
                    "Uninstaller",
                    hotseat_guest::install_app::run_uninstall(&id, entry.as_deref()),
                );
            }
            Some(App::Container) => return app_host(),
            None => {}
        }
        let pid1 = is_pid1();
        let sandbox = std::env::var_os(SANDBOX_ENV);
        // Each step skips what is set up already.
        if sets_up_vm(pid1, sandbox.as_deref()) {
            boot();
        }
        let code = match run(args, pid1, sandbox.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                tracing::error!(%error, "the Seat stopped");
                ExitCode::FAILURE
            }
        };
        if pid1 {
            // PID 1 must never exit: the kernel would panic. Under libkrun
            // the guest just exits, and its init stops the VM.
            shut_down();
        } else if sets_up_vm(pid1, sandbox.as_deref()) {
            // What was written to the data disk reaches it before then.
            flush_disks();
        }
        code
    }

    fn run(args: Args, pid1: bool, sandbox: Option<&OsStr>) -> Result<(), String> {
        let endpoint = endpoint(&args)?;
        let user = SeatUser::from_system();
        prepare_home(user);
        let viewport = Viewport {
            width: args.width,
            height: args.height,
            ..Viewport::default()
        };
        control::run(&GuestConfig {
            endpoint,
            egress: egress(&args),
            runtime_dir: args.runtime_dir,
            viewport,
            browser: args.browser,
            browser_args: browser_args(sandbox),
            user,
            // Under libkrun's init the guest still reaps its own apps.
            reap_children: sets_up_vm(pid1, sandbox),
            // Only a microVM's root can contain apps; elsewhere, as under
            // gVisor, they start unable to gain privileges.
            contain_apps: is_microvm(pid1, sandbox) && rustix::process::getuid().is_root(),
            xwayland: Some(XWaylandConfig {
                binary: args.xwayland,
                socket_dir: args.x11_dir,
            }),
            files_dir: args.files_dir,
            home: seat_home(user),
            cdp_port: args.cdp_port,
            apps_dirs: apps::default_dirs(&seat_home(user)),
            icon_dirs: apps::default_icon_dirs(&seat_home(user)),
            dbus_daemon: Some(args.dbus_daemon),
            a11y: None,
        })
        .map_err(|error| error.to_string())
    }

    #[cfg(target_os = "linux")]
    fn endpoint(args: &Args) -> Result<Endpoint, String> {
        match (&args.socket, args.vsock_port) {
            (Some(path), _) => Ok(Endpoint::Unix(path.clone())),
            (None, Some(port)) => Ok(Endpoint::Vsock(port)),
            (None, None) => Err("give --socket or --vsock-port".to_owned()),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn endpoint(args: &Args) -> Result<Endpoint, String> {
        args.socket
            .clone()
            .map(Endpoint::Unix)
            .ok_or_else(|| "give --socket".to_owned())
    }

    #[cfg(target_os = "linux")]
    fn egress(args: &Args) -> Option<Upstream> {
        match (&args.egress_socket, args.egress_vsock_port) {
            (Some(path), _) => Some(Upstream::Unix(path.clone())),
            (None, Some(port)) => Some(Upstream::Vsock(port)),
            (None, None) => None,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn egress(args: &Args) -> Option<Upstream> {
        args.egress_socket.clone().map(Upstream::Unix)
    }

    #[cfg(target_os = "linux")]
    fn is_pid1() -> bool {
        hotseat_guest::init::is_pid1()
    }

    #[cfg(not(target_os = "linux"))]
    fn is_pid1() -> bool {
        false
    }

    #[cfg(target_os = "linux")]
    fn boot() {
        hotseat_guest::init::mount_pseudo_filesystems();
        hotseat_guest::init::protect_from_oom_killer();
        hotseat_guest::init::tune_memory();
        hotseat_guest::init::enable_zram_swap();
        hotseat_guest::init::mount_data_disk();
        hotseat_guest::init::bring_up_loopback();
    }

    #[cfg(not(target_os = "linux"))]
    fn boot() {}

    #[cfg(target_os = "linux")]
    fn app_host() -> ExitCode {
        hotseat_guest::contain::run_app_host()
    }

    #[cfg(not(target_os = "linux"))]
    fn app_host() -> ExitCode {
        tracing::error!("the app container needs Linux");
        ExitCode::FAILURE
    }

    #[cfg(target_os = "linux")]
    fn prepare_home(user: Option<SeatUser>) {
        hotseat_guest::init::ensure_seat_home(user);
    }

    /// A guest run by hand elsewhere uses its own user's home as it is.
    #[cfg(not(target_os = "linux"))]
    fn prepare_home(_user: Option<SeatUser>) {}

    /// How long apps get to exit on shutdown before they are killed.
    #[cfg(target_os = "linux")]
    const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

    #[cfg(target_os = "linux")]
    fn shut_down() {
        hotseat_guest::init::stop_all_processes(SHUTDOWN_GRACE);
        if let Err(error) = hotseat_guest::init::power_off() {
            tracing::error!(%error, "powering off failed");
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn shut_down() {}

    #[cfg(target_os = "linux")]
    fn flush_disks() {
        rustix::fs::sync();
    }

    #[cfg(not(target_os = "linux"))]
    fn flush_disks() {}

    #[cfg(test)]
    mod tests {
        use clap::CommandFactory;

        use super::*;

        #[test]
        fn the_command_line_is_well_formed() {
            Args::command().debug_assert();
        }

        #[test]
        fn settings_is_a_subcommand_beside_the_guests_own_flags() {
            let args = Args::try_parse_from(["hotseat-guest", "settings"]).expect("parses");
            assert!(matches!(args.app, Some(App::Settings)));
            let args = Args::try_parse_from(["hotseat-guest", "files"]).expect("parses");
            assert!(matches!(
                args.app,
                Some(App::Files {
                    dir: None,
                    trash: false
                })
            ));
            let args =
                Args::try_parse_from(["hotseat-guest", "files", "--dir", "/home/seat/Desktop"])
                    .expect("parses");
            let Some(App::Files {
                dir: Some(dir),
                trash: false,
            }) = args.app
            else {
                panic!("files at a folder");
            };
            assert_eq!(dir, std::path::Path::new("/home/seat/Desktop"));
            let args = Args::try_parse_from(["hotseat-guest", "files", "--trash"]).expect("parses");
            assert!(matches!(
                args.app,
                Some(App::Files {
                    dir: None,
                    trash: true
                })
            ));
            assert!(
                Args::try_parse_from(["hotseat-guest", "files", "--trash", "--dir", "/a"]).is_err()
            );
            let args = Args::try_parse_from(["hotseat-guest", "--socket", "/s"]).expect("parses");
            assert!(args.app.is_none());
            assert!(Args::try_parse_from(["hotseat-guest", "--socket", "/s", "settings"]).is_err());
            let args = Args::try_parse_from(["hotseat-guest", "_app-host"]).expect("parses");
            assert!(matches!(args.app, Some(App::Container)));
        }

        #[test]
        fn the_viewers_take_a_file_and_the_editor_maybe_none() {
            let parse = |args: &[&str]| {
                Args::try_parse_from(std::iter::once("hotseat-guest").chain(args.iter().copied()))
                    .map(|args| args.app)
            };
            assert!(matches!(
                parse(&["image", "/home/seat/a.png"]),
                Ok(Some(App::Image { path: Some(path) })) if path == std::path::Path::new("/home/seat/a.png")
            ));
            assert!(matches!(
                parse(&["preview", "-a.txt"]),
                Ok(Some(App::Preview { path })) if path == std::path::Path::new("-a.txt")
            ));
            assert!(matches!(
                parse(&["edit"]),
                Ok(Some(App::Edit { path: None }))
            ));
            assert!(matches!(
                parse(&["edit", "notes.md"]),
                Ok(Some(App::Edit { path: Some(path) })) if path == std::path::Path::new("notes.md")
            ));
            assert!(matches!(parse(&["monitor"]), Ok(Some(App::Monitor))));
            assert!(matches!(
                parse(&["extract", "-code.tar.gz"]),
                Ok(Some(App::Extract { path })) if path == std::path::Path::new("-code.tar.gz")
            ));
            assert!(parse(&["extract"]).is_err());
            assert!(matches!(
                parse(&["install", "-tool.deb"]),
                Ok(Some(App::Install { path })) if path == std::path::Path::new("-tool.deb")
            ));
            assert!(parse(&["install"]).is_err());
            assert!(matches!(
                parse(&["image"]),
                Ok(Some(App::Image { path: None }))
            ));
            assert!(parse(&["preview"]).is_err());
        }

        #[test]
        fn open_takes_a_file_named_like_a_flag() {
            for target in ["-notes.txt", "notes.txt", "https://example.com"] {
                let args = Args::try_parse_from(["hotseat-guest", "open", target]).expect("parses");
                let Some(App::Open { target: parsed }) = args.app else {
                    panic!("open {target}");
                };
                assert_eq!(parsed, target);
            }
        }

        #[test]
        fn the_browser_drops_its_own_sandbox_only_where_the_kernel_lacks_it() {
            const ALWAYS: [&str; 7] = [
                "--ozone-platform=wayland",
                "--disable-gpu",
                "--disable-smooth-scrolling",
                "--no-first-run",
                "--no-default-browser-check",
                "--hide-crash-restore-bubble",
                "--disable-session-crashed-bubble",
            ];
            for sandbox in ["gvisor", "libkrun"] {
                let mut expected: Vec<&str> = ALWAYS.to_vec();
                expected.extend(["--no-sandbox", "--disable-dev-shm-usage", "--test-type"]);
                assert_eq!(
                    browser_args(Some(OsStr::new(sandbox))),
                    expected,
                    "{sandbox}"
                );
            }
            for sandbox in [
                None,
                Some(OsStr::new("")),
                Some(OsStr::new("firecracker")),
                Some(OsStr::new("libkrun2")),
            ] {
                assert_eq!(browser_args(sandbox), ALWAYS, "{sandbox:?}");
            }
        }

        #[test]
        fn the_vm_is_set_up_as_init_or_under_libkruns_init() {
            assert!(sets_up_vm(true, None));
            assert!(sets_up_vm(true, Some(OsStr::new("gvisor"))));
            assert!(sets_up_vm(false, Some(OsStr::new("libkrun"))));
            assert!(!sets_up_vm(false, None));
            assert!(!sets_up_vm(false, Some(OsStr::new("gvisor"))));
            assert!(is_microvm(true, None));
            assert!(is_microvm(false, Some(OsStr::new("libkrun"))));
            assert!(!is_microvm(true, Some(OsStr::new("gvisor"))));
            assert!(!is_microvm(false, Some(OsStr::new("gvisor"))));
            assert!(!is_microvm(false, None));
        }

        #[test]
        fn the_hosts_egress_proxy_is_named_at_the_command_line() {
            let args = Args::try_parse_from(["hotseat-guest", "--socket", "/s"]).expect("parses");
            assert_eq!(egress(&args), None);
            let args = Args::try_parse_from([
                "hotseat-guest",
                "--socket",
                "/run/hotseat-host/guest.sock",
                "--egress-socket",
                "/run/hotseat-egress/egress.sock",
            ])
            .expect("parses");
            assert_eq!(
                egress(&args),
                Some(Upstream::Unix("/run/hotseat-egress/egress.sock".into()))
            );
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn a_microvm_reaches_the_hosts_egress_proxy_over_vsock() {
            let args = Args::try_parse_from([
                "hotseat-guest",
                "--vsock-port",
                "1024",
                "--egress-vsock-port",
                "1080",
            ])
            .expect("parses");
            assert_eq!(egress(&args), Some(Upstream::Vsock(1080)));
            assert!(
                Args::try_parse_from([
                    "hotseat-guest",
                    "--vsock-port",
                    "1024",
                    "--egress-vsock-port",
                    "1080",
                    "--egress-socket",
                    "/e.sock",
                ])
                .is_err(),
                "one way out"
            );
        }

        #[test]
        fn the_screen_size_is_checked_at_the_command_line() {
            for size in ["0", "4097", "20000"] {
                assert!(
                    Args::try_parse_from(["hotseat-guest", "--socket", "/s", "--width", size])
                        .is_err(),
                    "{size}"
                );
            }
            let args = Args::try_parse_from([
                "hotseat-guest",
                "--socket",
                "/s",
                "--width",
                "4096",
                "--height",
                "1",
            ])
            .expect("parses");
            assert_eq!((args.width, args.height), (4096, 1));
        }
    }
}
