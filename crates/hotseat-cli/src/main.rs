//! `hotseat`: the one binary people install to run, open and manage Seats.

// The CLI's output is its interface; libraries log through `tracing`.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod assets;
mod update;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand};
use hotseat_host::api::{self, ApiConfig};
use hotseat_host::driver::libkrun::{self, KrunVm, LibkrunStatus};
use hotseat_host::driver::{GUEST_PATH, default_data_dir, firecracker, gvisor, open_driver};
use hotseat_host::guest_conn::GuestConn;
use hotseat_host::tokens::MAX_TTL_SECONDS;
use hotseat_host::{
    DriverConfig, DriverKind, EgressGuard, EgressRules, HostError, SeatManager, TokenSigner,
    ViewerScope,
};
use hotseat_proto::{EgressPolicy, SeatId, SeatInfo, SeatSpec, Theme, ThemeConfig};
use http_body_util::{BodyExt, Full, Limited};
use hyper::http::uri::Authority;
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The host `ls`, `open`, `rm`, `pause` and `resume` talk to by default.
const DEFAULT_HOST: &str = "http://127.0.0.1:7420";
/// Where `serve` and `up` listen by default: [`DEFAULT_HOST`]'s address.
const DEFAULT_LISTEN: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7420);
/// How long a host already listening has to say it is a Hotseat host.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a host has to boot a Seat: longer than the host itself waits
/// for one.
const CREATE_SEAT_TIMEOUT: Duration = Duration::from_secs(90);
/// The largest answer the CLI reads from a host: 4 MiB.
const MAX_RESPONSE_LEN: usize = 4 * 1024 * 1024;
/// How long a host has to answer, connecting included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a golden snapshot's Seat may take to boot.
const GOLDEN_BOOT_TIMEOUT: Duration = Duration::from_secs(120);
/// The sandbox settings, by argument id and flag, that only a host `up`
/// starts itself can take.
const SANDBOX_FLAGS: [(&str, &str); 5] = [
    ("rootfs", "--rootfs"),
    ("kernel", "--kernel"),
    ("data_dir", "--data-dir"),
    ("firecracker_bin", "--firecracker-bin"),
    ("runsc_bin", "--runsc-bin"),
];

/// The desktop runtime for AI agents.
#[derive(Debug, Parser)]
#[command(name = "hotseat", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Where Seats boot from, and the sandboxes' own programs.
#[derive(Debug, Clone, clap::Args)]
struct SandboxArgs {
    /// The Seat root file system: the `rootfs.squashfs` built by
    /// `image/rootfs/build.sh` for Firecracker, the directory it builds with
    /// `--format=dir` for gVisor, either for libkrun. In the data
    /// directory's `releases/v<version>` by default (the data directory
    /// itself for a development build), downloaded there when missing: the
    /// image for libkrun on arm64, the directory on amd64, whose libkrun
    /// kernel reads no squashfs.
    #[arg(long, env = "HOTSEAT_ROOTFS")]
    rootfs: Option<PathBuf>,
    /// The guest kernel Firecracker boots, built by `image/kernel/build.sh`.
    /// `vmlinux` beside the default root file system by default.
    #[arg(long, env = "HOTSEAT_KERNEL")]
    kernel: Option<PathBuf>,
    /// Where root file systems, kernels and persistent profiles live.
    /// `$XDG_DATA_HOME/hotseat` by default.
    #[arg(long, env = "HOTSEAT_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// The `firecracker` binary.
    #[arg(long, default_value = firecracker::DEFAULT_BIN)]
    firecracker_bin: PathBuf,
    /// The `runsc` binary.
    #[arg(long, default_value = gvisor::DEFAULT_BIN)]
    runsc_bin: PathBuf,
}

impl SandboxArgs {
    /// What the `kind` driver boots from: what was asked for, or this
    /// version's images in the data directory.
    fn config(&self, kind: DriverKind) -> DriverConfig {
        let data_dir = self.data_dir.clone().unwrap_or_else(default_data_dir);
        let images = assets::default_images_dir(&data_dir, env!("CARGO_PKG_VERSION"));
        DriverConfig {
            rootfs: self
                .rootfs
                .clone()
                .unwrap_or_else(|| assets::default_rootfs(kind, &images)),
            kernel: self
                .kernel
                .clone()
                .unwrap_or_else(|| images.join("vmlinux")),
            data_dir,
            firecracker_bin: self.firecracker_bin.clone(),
            runsc_bin: self.runsc_bin.clone(),
        }
    }
}

/// Which host to talk to.
#[derive(Debug, Clone, clap::Args)]
struct HostArgs {
    /// The host's address.
    #[arg(long, env = "HOTSEAT_HOST", default_value = DEFAULT_HOST)]
    host: String,
    /// The host's API key.
    #[arg(long, env = "HOTSEAT_API_KEY", hide_env_values = true)]
    api_key: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the Seat API over HTTP and WebSocket.
    Serve {
        /// The address to listen on.
        #[arg(long, default_value = "127.0.0.1:7420")]
        listen: SocketAddr,
        /// The sandbox to run Seats in: firecracker, libkrun or gvisor.
        /// Detected from the host when left out.
        #[arg(long)]
        driver: Option<DriverKind>,
        /// The key every API call must bear, as `Authorization: Bearer`.
        #[arg(long, env = "HOTSEAT_API_KEY", hide_env_values = true)]
        api_key: Option<String>,
        #[command(flatten)]
        sandbox: SandboxArgs,
    },
    /// Start a Seat and open it in the browser.
    ///
    /// Without `--listen`, the Seat starts on the host already serving
    /// 127.0.0.1:7420 if there is one, and `up` returns; otherwise `up`
    /// serves there itself until Ctrl+C, so `ls`, `open` and `rm` reach it.
    Up {
        /// The sandbox to run the Seat in: firecracker, libkrun or gvisor.
        #[arg(long)]
        driver: Option<DriverKind>,
        #[command(flatten)]
        sandbox: SandboxArgs,
        /// Serve the Seat on this address, always on a host of its own,
        /// such as 127.0.0.1:0 for a free port.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// The key every API call must bear: the running host's, or the
        /// one to serve with.
        #[arg(long, env = "HOTSEAT_API_KEY", hide_env_values = true)]
        api_key: Option<String>,
        /// Print the viewer's address instead of opening the browser.
        #[arg(long)]
        no_open: bool,
        /// The Seat's outbound network access: `deny`, `allow` (any public
        /// host), or a comma-separated list of hosts, wildcards and CIDRs
        /// (`github.com,*.openai.com`). Private networks, loopback and
        /// cloud metadata stay blocked whatever it says.
        #[arg(long, value_name = "POLICY", default_value = "deny", value_parser = parse_egress)]
        egress: EgressPolicy,
        /// Turn off desktop and app animations across the Seat.
        #[arg(long)]
        reduced_motion: bool,
        /// Lock theme settings set at launch so they cannot be changed in the UI.
        #[arg(long)]
        lock_theme: bool,
    },
    /// List Seats.
    Ls {
        #[command(flatten)]
        host: HostArgs,
    },
    /// Open a Seat's live desktop in the browser.
    Open {
        /// The Seat's id.
        id: SeatId,
        #[command(flatten)]
        host: HostArgs,
        /// Print the viewer's address instead of opening the browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Hibernate a Seat to disk.
    Pause {
        /// The Seat's id.
        id: SeatId,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Wake a paused Seat.
    Resume {
        /// The Seat's id.
        id: SeatId,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Destroy a Seat and its disk.
    Rm {
        /// The Seat's id.
        id: SeatId,
        #[command(flatten)]
        host: HostArgs,
    },
    /// Serve a Seat's tools to an MCP client over standard input and
    /// output.
    Mcp {
        #[command(flatten)]
        host: HostArgs,
        /// The Seat the tools act on when a call names none; the only one
        /// running without it.
        #[arg(long, env = "HOTSEAT_SEAT")]
        seat: Option<SeatId>,
    },
    /// Check that this machine can run Seats.
    Doctor {
        #[command(flatten)]
        sandbox: SandboxArgs,
    },
    /// Build Seat images.
    Image {
        #[command(subcommand)]
        command: BuildCommand,
    },
    /// Build golden snapshots.
    Snapshot {
        #[command(subcommand)]
        command: SnapshotCommand,
    },
    /// Replace this `hotseat` with the latest release, and on macOS the
    /// libkrun it runs Seats with.
    Update {
        /// Install this release instead, such as v0.2.0, even when it is
        /// older.
        #[arg(long, value_name = "TAG", value_parser = update::parse_tag)]
        version: Option<String>,
        /// Only say whether a newer release is out.
        #[arg(long, conflicts_with = "version")]
        check: bool,
        /// Where libkrun goes. `$XDG_DATA_HOME/hotseat` by default.
        #[arg(long, env = "HOTSEAT_DATA_DIR")]
        data_dir: Option<PathBuf>,
    },
    /// Run one libkrun VM in this process; the libkrun driver starts it.
    #[command(name = "_krun-vm", hide = true)]
    KrunVm {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        egress_socket: PathBuf,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..))]
        vcpus: u8,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        memory_mb: u32,
        /// The root directory is shared with other Seats: read it only.
        #[arg(long)]
        shared_root: bool,
        #[arg(long)]
        disk: Option<PathBuf>,
        /// The disk outlives the Seat: flush guest writes to the host's OS buffers.
        #[arg(long, requires = "disk")]
        persistent_disk: bool,
    },
}

#[derive(Debug, Subcommand)]
enum BuildCommand {
    /// Build it.
    Build,
}

#[derive(Debug, Subcommand)]
enum SnapshotCommand {
    /// Boot a Seat in Firecracker until its desktop is ready, and save it
    /// as a snapshot.
    Build {
        /// The directory to write the snapshot to.
        #[arg(long)]
        out: PathBuf,
        #[command(flatten)]
        sandbox: SandboxArgs,
    },
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("`hotseat {command}` is not implemented yet")]
    NotYetImplemented { command: &'static str },
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Usage(String),
    #[error("couldn't reach the host at {host}: {reason}")]
    Unreachable { host: String, reason: String },
    #[error("no Hotseat host is running at {host}; start one with `hotseat up` or `hotseat serve`")]
    NoHost { host: String },
    #[error("{message} ({code}, HTTP {status})")]
    Api {
        status: u16,
        code: String,
        message: String,
    },
    #[error("{0}")]
    Assets(String),
    #[error("this machine can't run Seats yet; see the checks above")]
    NotReady,
    #[error("stopped by a signal")]
    Interrupted,
    #[error("seat {0} stopped")]
    SeatStopped(SeatId),
}

/// The driver to run Seats with: the one asked for, or the host's best.
/// Resolved before anything else, so a host no driver runs on hears so first.
fn resolve_driver(driver: Option<DriverKind>) -> Result<DriverKind, HostError> {
    driver.map_or_else(DriverKind::detect, Ok)
}

/// The sandbox flags given on `up`'s command line itself, not taken from
/// the environment or defaults.
fn sandbox_overrides(matches: &ArgMatches) -> Vec<&'static str> {
    let Some(("up", up)) = matches.subcommand() else {
        return Vec::new();
    };
    SANDBOX_FLAGS
        .into_iter()
        .filter(|(id, _)| up.value_source(id) == Some(ValueSource::CommandLine))
        .map(|(_, flag)| flag)
        .collect()
}

fn main() -> ExitCode {
    let matches = Cli::command().get_matches();
    let overrides = sandbox_overrides(&matches);
    let command = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli.command,
        Err(error) => error.exit(),
    };
    let result = match command {
        // Never returns on success: the process becomes the VM.
        Command::KrunVm {
            root,
            shared_root,
            socket,
            egress_socket,
            vcpus,
            memory_mb,
            disk,
            persistent_disk,
        } => libkrun::enter_vm(&KrunVm {
            root,
            shared_root,
            socket,
            egress_socket,
            vcpus,
            memory_mb,
            disk,
            persistent_disk,
        })
        .map(|_| ())
        .map_err(CliError::from),
        command => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(CliError::from)
            .and_then(|runtime| runtime.block_on(run(command, &overrides))),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hotseat: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Where the once-a-day update check keeps its record for `command`, or
/// `None` for a command that never checks: `mcp`, whose standard output is
/// its protocol, `update` itself, and the builders.
fn update_check_dir(command: &Command) -> Option<PathBuf> {
    let sandbox = match command {
        Command::Serve { sandbox, .. }
        | Command::Up { sandbox, .. }
        | Command::Doctor { sandbox } => Some(sandbox),
        Command::Ls { .. }
        | Command::Open { .. }
        | Command::Pause { .. }
        | Command::Resume { .. }
        | Command::Rm { .. } => None,
        Command::Mcp { .. }
        | Command::Update { .. }
        | Command::Image { .. }
        | Command::Snapshot { .. }
        | Command::KrunVm { .. } => return None,
    };
    let data_dir = match sandbox {
        Some(sandbox) => sandbox.data_dir.clone(),
        None => std::env::var_os("HOTSEAT_DATA_DIR")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from),
    };
    Some(data_dir.unwrap_or_else(default_data_dir))
}

/// Runs `command`, checking for a newer release meanwhile when it is one
/// that does; `overrides` are the sandbox flags given on `up`'s command
/// line.
async fn run(command: Command, overrides: &[&str]) -> Result<(), CliError> {
    let check = update_check_dir(&command).map(update::spawn_check);
    let result = run_command(command, overrides).await;
    if let Some(check) = check {
        update::finish_check(check).await;
    }
    result
}

async fn run_command(command: Command, overrides: &[&str]) -> Result<(), CliError> {
    match command {
        Command::Serve {
            listen,
            driver,
            api_key,
            sandbox,
        } => serve(listen, driver, api_key, &sandbox).await,
        Command::Up {
            driver,
            sandbox,
            listen,
            api_key,
            no_open,
            egress,
            reduced_motion,
            lock_theme,
        } => {
            let theme = if reduced_motion || lock_theme {
                Theme::Config(Box::new(ThemeConfig {
                    reduced_motion: reduced_motion.then_some(true),
                    locked: lock_theme.then_some(true),
                    ..ThemeConfig::default()
                }))
            } else {
                Theme::default()
            };
            up(
                UpArgs {
                    listen,
                    driver,
                    api_key,
                    overrides,
                    // A person watches the Seat `up` opens, so it plays
                    // the Seat's sound; API and SDK Seats stay silent
                    // unless they ask.
                    spec: SeatSpec {
                        egress,
                        audio: true,
                        theme,
                        ..SeatSpec::default()
                    },
                },
                &sandbox,
                no_open,
            )
            .await
        }
        Command::Ls { host } => ls(&Client::new(&host)?).await,
        Command::Open { id, host, no_open } => {
            let client = Client::new(&host)?;
            show_viewer(&client.viewer_url(&id).await?, no_open);
            Ok(())
        }
        Command::Rm { id, host } => {
            Client::new(&host)?
                .call(Method::DELETE, &format!("/v1/seats/{id}"), None)
                .await?;
            println!("Destroyed {id}");
            Ok(())
        }
        Command::Pause { id, host } => {
            Client::new(&host)?
                .call(Method::POST, &format!("/v1/seats/{id}/pause"), None)
                .await?;
            println!("Paused {id}");
            Ok(())
        }
        Command::Resume { id, host } => {
            Client::new(&host)?
                .call(Method::POST, &format!("/v1/seats/{id}/resume"), None)
                .await?;
            println!("Resumed {id}");
            Ok(())
        }
        Command::Mcp { host, seat } => mcp(&host, seat).await,
        Command::Update {
            version,
            check,
            data_dir,
        } => update::update(version, check, data_dir).await,
        Command::Doctor { sandbox } => doctor(&sandbox),
        Command::Image { .. } => Err(CliError::NotYetImplemented {
            command: "image build",
        }),
        Command::Snapshot {
            command: SnapshotCommand::Build { out, sandbox },
        } => build_snapshot(&out, &sandbox).await,
        Command::KrunVm { .. } => Err(CliError::Usage(
            "_krun-vm runs outside the async runtime".to_owned(),
        )),
    }
}

// ---- Serving ------------------------------------------------------------------

/// Whether `token` is made only of what a viewer token is: base64url and
/// a dot.
fn is_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// The API key to serve with. An empty one is refused: it would look like a
/// key, but no caller could bear it.
fn checked_api_key(api_key: Option<String>) -> Result<Option<String>, CliError> {
    match api_key {
        Some(ref key) if key.trim().is_empty() => {
            Err(CliError::Usage("--api-key must not be empty".to_owned()))
        }
        api_key => Ok(api_key),
    }
}

/// A host on `listen`, until a signal stops it and every Seat.
struct LocalHost {
    manager: Arc<SeatManager>,
    addr: SocketAddr,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
    stop_server: tokio::sync::oneshot::Sender<()>,
    /// Shared hold on this version's managed release images, kept alive
    /// until every Seat has stopped so newer versions don't prune them.
    release_lease: Option<assets::ReleaseLease>,
}

async fn start_host(
    listen: SocketAddr,
    driver: Option<DriverKind>,
    api_key: Option<String>,
    sandbox: &SandboxArgs,
) -> Result<LocalHost, CliError> {
    let api_key = checked_api_key(api_key)?;
    let kind = resolve_driver(driver)?;
    let config = sandbox.config(kind);
    let release_lease = assets::ensure_assets(kind, sandbox, &config).await?;
    let driver = open_driver(kind, &config)?;
    let manager = Arc::new(SeatManager::new_with_snapshots_dir(
        driver,
        TokenSigner::generate()?,
        &config.data_dir.join("snapshots"),
    )?);
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    if api_key.is_none() && !addr.ip().is_loopback() {
        eprintln!(
            "hotseat: warning: serving {addr} without an API key; anyone who reaches it can drive Seats"
        );
    }
    let router = api::router(
        Arc::clone(&manager),
        ApiConfig {
            api_key,
            listen: addr,
            viewer_idle_timeout: api::VIEWER_IDLE_TIMEOUT,
        },
    );
    let (stop_server, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(api::serve(listener, router, async {
        let _ = stopped.await;
    }));
    Ok(LocalHost {
        manager,
        addr,
        server,
        stop_server,
        release_lease,
    })
}

impl LocalHost {
    /// Waits for Ctrl+C or `SIGTERM`, then destroys every Seat and stops.
    async fn run_until_signal(self) -> Result<(), CliError> {
        self.run_until(std::future::pending()).await
    }

    /// Waits for Ctrl+C or `SIGTERM`, or for `failed` to say why the host
    /// has nothing left to serve, then destroys every Seat and stops.
    async fn run_until(self, failed: impl Future<Output = CliError>) -> Result<(), CliError> {
        let ended = tokio::select! {
            signal = shutdown_signal() => signal.map_err(CliError::from),
            error = failed => Err(error),
        };
        // Every Seat goes, even when the signal couldn't be waited for.
        self.stop().await?;
        ended
    }

    /// Destroys every Seat and stops serving.
    async fn stop(self) -> Result<(), CliError> {
        eprintln!("hotseat: stopping every Seat");
        // Seats first: their streams close, so the server can stop.
        self.manager.shutdown_all().await;
        let _ = self.stop_server.send(());
        self.server
            .await
            .map_err(|error| CliError::Io(std::io::Error::other(error)))??;
        drop(self.release_lease);
        Ok(())
    }
}

async fn shutdown_signal() -> std::io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        _ = terminate.recv() => Ok(()),
    }
}

/// What to log, by `rust_log`: a level, such as `debug`, and levels for
/// targets, such as `info,hotseat_guest=debug` for what each Seat's VM
/// writes. Targets it names nothing for log at `info`, as does everything
/// when it is unset or can't be read.
fn log_filter(rust_log: Option<&str>) -> Targets {
    let targets = rust_log
        .map(str::trim)
        .filter(|directives| !directives.is_empty())
        .and_then(|directives| directives.parse::<Targets>().ok())
        .unwrap_or_default();
    if targets.default_level().is_some() {
        targets
    } else {
        targets.with_default(LevelFilter::INFO)
    }
}

/// Logs to standard error as [`log_filter`] reads `RUST_LOG`.
fn init_logging() {
    let rust_log = std::env::var("RUST_LOG").ok();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_target(false),
        )
        .with(log_filter(rust_log.as_deref()))
        .init();
}

async fn serve(
    listen: SocketAddr,
    driver: Option<DriverKind>,
    api_key: Option<String>,
    sandbox: &SandboxArgs,
) -> Result<(), CliError> {
    init_logging();
    let host = start_host(listen, driver, api_key, sandbox).await?;
    tracing::info!(address = %host.addr, driver = host.manager.driver_name(), "serving the Seat API");
    host.run_until_signal().await
}

/// Serves MCP on standard input and output, logging to standard error
/// alone: standard output carries nothing but the protocol.
async fn mcp(host: &HostArgs, seat: Option<SeatId>) -> Result<(), CliError> {
    init_logging();
    let client = hotseat_mcp::HostClient::new(&host.host, host.api_key.clone())
        .map_err(|error| CliError::Usage(error.to_string()))?;
    let server = hotseat_mcp::Server::new(client, seat);
    let input = tokio::io::BufReader::new(tokio::io::stdin());
    hotseat_mcp::serve(server, input, tokio::io::stdout()).await?;
    Ok(())
}

/// Where `up` starts its Seat.
#[derive(Debug)]
enum UpPlan {
    /// On the Hotseat host already serving there.
    Attach(Client),
    /// On a host of its own, serving this address.
    Serve(SocketAddr),
}

/// What `up` was asked for, beyond the sandbox's settings.
#[derive(Debug)]
struct UpArgs<'a> {
    /// The address to serve on, when given.
    listen: Option<SocketAddr>,
    driver: Option<DriverKind>,
    api_key: Option<String>,
    /// The sandbox flags given on the command line, which a running host
    /// can't take.
    overrides: &'a [&'a str],
    /// The Seat to start.
    spec: SeatSpec,
}

/// `--egress`: `deny` or `allow`, in any case, or a comma-separated
/// allowlist, each entry trimmed and checked as the host checks it.
fn parse_egress(value: &str) -> Result<EgressPolicy, String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("deny") {
        return Ok(EgressPolicy::Deny);
    }
    if value.eq_ignore_ascii_case("allow") {
        return Ok(EgressPolicy::Allow);
    }
    let policy = EgressPolicy::Allowlist {
        hosts: value
            .split(',')
            .map(|host| host.trim().to_owned())
            .collect(),
    };
    match EgressRules::compile(&policy) {
        Ok(_) => Ok(policy),
        Err(HostError::InvalidSpec(why)) => Err(format!(
            "{why}; give deny, allow, or comma-separated hosts, wildcards or CIDRs"
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// Where `up` starts its Seat: on a host of its own on `listen` when one
/// is given; else on the Hotseat host already serving `default`, or on a
/// host of its own there when nothing Hotseat answers. A running host
/// keeps its own driver and sandbox, so `up` refuses to attach when asked
/// for others.
async fn plan_up(
    args: &UpArgs<'_>,
    default: SocketAddr,
    api_key: Option<&str>,
) -> Result<UpPlan, CliError> {
    if let Some(listen) = args.listen {
        return Ok(UpPlan::Serve(listen));
    }
    let client = Client::new(&HostArgs {
        host: format!("http://{default}"),
        api_key: api_key.map(str::to_owned),
    })?;
    let Some(running) = client.running_driver().await else {
        return Ok(UpPlan::Serve(default));
    };
    if let Some(driver) = args.driver.filter(|&driver| driver != running) {
        return Err(CliError::Usage(format!(
            "the Hotseat host at {} runs Seats with {running}, not {driver}; stop it, or pass \
             --listen to serve a host of your own",
            client.base
        )));
    }
    if !args.overrides.is_empty() {
        return Err(CliError::Usage(format!(
            "a Hotseat host is already running at {}, with its own settings, so {} can't apply; \
             stop it, or pass --listen <addr> to start a separate host with them",
            client.base,
            args.overrides.join(", ")
        )));
    }
    Ok(UpPlan::Attach(client))
}

/// What a failure to start serving on `listen` means: an address in use
/// is named plainly, as one `up` probed and found no Hotseat host on when
/// it chose the address itself (`requested` is false).
fn serve_error(error: CliError, listen: SocketAddr, requested: bool) -> CliError {
    match error {
        CliError::Io(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            CliError::Usage(if requested {
                format!(
                    "{listen} is already in use; stop what serves there, or pass --listen with \
                     another address"
                )
            } else {
                format!(
                    "{listen} is in use by something other than a Hotseat host; stop it, or \
                     pass --listen to serve elsewhere"
                )
            })
        }
        error => error,
    }
}

async fn up(args: UpArgs<'_>, sandbox: &SandboxArgs, no_open: bool) -> Result<(), CliError> {
    init_logging();
    let api_key = checked_api_key(args.api_key.clone())?;
    let listen = match plan_up(&args, DEFAULT_LISTEN, api_key.as_deref()).await? {
        UpPlan::Attach(client) => {
            let (id, url) = client.start_seat(&args.spec).await?;
            println!(
                "Seat {id} is up on the host at {}. `hotseat rm {id}` stops it.",
                client.base
            );
            show_viewer(&url, no_open);
            return Ok(());
        }
        UpPlan::Serve(listen) => listen,
    };
    let host = start_host(listen, args.driver, api_key, sandbox)
        .await
        .map_err(|error| serve_error(error, listen, args.listen.is_some()))?;
    // Ctrl+C while the Seat boots stops it too: the boot is dropped, which
    // kills its VM. However `up` ends, every Seat goes with it.
    let up = tokio::select! {
        opened = open_seat(&host, args.spec, no_open) => opened.map(Some),
        signal = shutdown_signal() => signal.map(|()| None).map_err(CliError::from),
    };
    match up {
        // The Seat stopping on its own, its VM gone, ends `up` too once no
        // other Seat is still running or paused on this host.
        Ok(Some(id)) => {
            let manager = Arc::clone(&host.manager);
            host.run_until(async move {
                manager.wait_until_idle().await;
                CliError::SeatStopped(id)
            })
            .await
        }
        Ok(None) => host.stop().await,
        Err(error) => {
            if let Err(stop) = host.stop().await {
                eprintln!("hotseat: {stop}");
            }
            Err(error)
        }
    }
}

/// Starts a Seat on `host` and shows its viewer; the Seat's id. The
/// viewer's token lasts as long as a token may: the host disconnects an
/// idle viewer itself.
async fn open_seat(host: &LocalHost, spec: SeatSpec, no_open: bool) -> Result<SeatId, CliError> {
    let seat = host.manager.create_seat(spec).await?;
    let token = host
        .manager
        .create_viewer_token(&seat.id, ViewerScope::Human, MAX_TTL_SECONDS)?;
    println!("Seat {} is up. Ctrl+C stops it.", seat.id);
    show_viewer(
        &format!(
            "http://{}/viewer/{}#token={}",
            host.addr, seat.id, token.token
        ),
        no_open,
    );
    Ok(seat.id)
}

/// Boots a Seat in Firecracker, waits for its desktop, and pauses it into
/// `out`: a golden snapshot. The Seat goes either way, Ctrl+C or `SIGTERM`
/// included.
async fn build_snapshot(out: &Path, sandbox: &SandboxArgs) -> Result<(), CliError> {
    init_logging();
    let config = sandbox.config(DriverKind::Firecracker);
    let _release_lease = assets::ensure_assets(DriverKind::Firecracker, sandbox, &config).await?;
    let driver = open_driver(DriverKind::Firecracker, &config)?;
    let egress = Arc::new(EgressGuard::new(EgressRules::deny()));
    let spec = SeatSpec::default();
    // A boot cut short is dropped, which kills its VM and deletes its
    // directory.
    let seat = tokio::select! {
        seat = driver.create(&spec, &egress) => seat?,
        signal = shutdown_signal() => return Err(interrupted(signal)),
    };
    let built = tokio::select! {
        built = async {
            let (conn, _ready) = GuestConn::connect(seat.transport(), GOLDEN_BOOT_TIMEOUT).await?;
            // The guest waits for its next host, as it does in every snapshot.
            drop(conn);
            seat.pause(out).await
        } => built.map_err(CliError::from),
        signal = shutdown_signal() => Err(interrupted(signal)),
    };
    let destroyed = seat.destroy().await;
    built?;
    destroyed?;
    println!("Wrote a golden snapshot to {}", out.display());
    Ok(())
}

/// Why a command stopped when a signal came, or waiting for one failed.
fn interrupted(signal: std::io::Result<()>) -> CliError {
    signal.map_or_else(CliError::from, |()| CliError::Interrupted)
}

/// Prints the viewer's address and, unless `no_open`, opens it.
fn show_viewer(url: &str, no_open: bool) {
    println!("{url}");
    if no_open {
        return;
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(error) = std::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        eprintln!("hotseat: couldn't open the browser ({error}); open the address above");
    }
}

// ---- Talking to a host --------------------------------------------------------

/// A plain HTTP/1.1 client for one host.
#[derive(Debug)]
struct Client {
    /// `http://host:port`.
    base: String,
    /// `host:port`.
    authority: String,
    api_key: Option<String>,
}

impl Client {
    fn new(args: &HostArgs) -> Result<Self, CliError> {
        let base = args.host.trim_end_matches('/');
        let authority = base.strip_prefix("http://").ok_or_else(|| {
            CliError::Usage(format!(
                "--host {base} isn't an http:// address; the CLI speaks plain HTTP to the host, \
                 so reach a TLS host through a tunnel"
            ))
        })?;
        let invalid = || {
            CliError::Usage(format!(
                "--host {base} must be http://host:port, with no user, path, query or fragment"
            ))
        };
        if authority.contains(['/', '@', '?', '#']) || authority.contains(char::is_whitespace) {
            return Err(invalid());
        }
        let parsed: Authority = authority.parse().map_err(|_| invalid())?;
        if parsed.host().is_empty() {
            return Err(invalid());
        }
        let port = if parsed.as_str().len() == parsed.host().len() {
            80
        } else {
            parsed.port_u16().ok_or_else(invalid)?
        };
        let authority = format!("{}:{port}", parsed.host());
        Ok(Self {
            base: base.to_owned(),
            authority,
            api_key: args.api_key.clone().filter(|key| !key.is_empty()),
        })
    }

    fn unreachable(&self, reason: &impl ToString) -> CliError {
        CliError::Unreachable {
            host: self.base.clone(),
            reason: reason.to_string(),
        }
    }

    /// Sends one request; an error answer becomes [`CliError::Api`]. The
    /// host has [`REQUEST_TIMEOUT`] to answer, with at most
    /// [`MAX_RESPONSE_LEN`] bytes.
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Bytes, CliError> {
        self.call_within(REQUEST_TIMEOUT, method, path, body).await
    }

    /// [`Client::call`], with `timeout` to answer.
    async fn call_within(
        &self,
        timeout: Duration,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Bytes, CliError> {
        tokio::time::timeout(timeout, self.exchange(method, path, body))
            .await
            .map_err(|_| {
                self.unreachable(&format!("no answer within {} seconds", timeout.as_secs()))
            })?
    }

    /// The driver of the Hotseat host at this address, or `None` when
    /// nothing answers as one within [`PROBE_TIMEOUT`]: a health check
    /// that is `ok`, names a driver Hotseat has and counts its Seats.
    async fn running_driver(&self) -> Option<DriverKind> {
        let body = self
            .call_within(PROBE_TIMEOUT, Method::GET, "/v1/health", None)
            .await
            .ok()?;
        let health: Value = serde_json::from_slice(&body).ok()?;
        if health["status"] != "ok" || !health["seats"].is_u64() {
            return None;
        }
        health["driver"].as_str()?.parse().ok()
    }

    /// The address of `id`'s viewer, with a new token for a person that
    /// lasts as long as a token may: the host disconnects an idle viewer
    /// itself.
    async fn viewer_url(&self, id: &SeatId) -> Result<String, CliError> {
        let token = self
            .json(
                Method::POST,
                &format!("/v1/seats/{id}/viewer-tokens"),
                Some(json!({ "mode": "human", "ttlSeconds": MAX_TTL_SECONDS })),
            )
            .await?;
        // The token goes into a URL as is, so it must be one.
        let token = token["token"]
            .as_str()
            .filter(|token| is_token(token))
            .ok_or_else(|| CliError::Usage("the host answered without a token".to_owned()))?;
        Ok(format!("{}/viewer/{id}#token={token}", self.base))
    }

    /// Starts a Seat as `spec` says on the host: its id and its viewer's
    /// address.
    async fn start_seat(&self, spec: &SeatSpec) -> Result<(SeatId, String), CliError> {
        let spec = serde_json::to_value(spec).map_err(|error| {
            CliError::Usage(format!("the Seat's settings don't serialize: {error}"))
        })?;
        let body = self
            .call_within(CREATE_SEAT_TIMEOUT, Method::POST, "/v1/seats", Some(spec))
            .await?;
        let seat: SeatInfo = serde_json::from_slice(&body).map_err(|error| {
            CliError::Usage(format!("the host answered with a bad seat: {error}"))
        })?;
        match self.viewer_url(&seat.id).await {
            Ok(url) => Ok((seat.id, url)),
            Err(error) => {
                if self
                    .call(Method::DELETE, &format!("/v1/seats/{}", seat.id), None)
                    .await
                    .is_err()
                {
                    return Err(CliError::Usage(format!(
                        "{error}; created seat {} may still be running (stop it with `hotseat rm \
                         {}`)",
                        seat.id, seat.id
                    )));
                }
                Err(error)
            }
        }
    }

    async fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Bytes, CliError> {
        let stream = tokio::net::TcpStream::connect(&self.authority)
            .await
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::ConnectionRefused {
                    CliError::NoHost {
                        host: self.base.clone(),
                    }
                } else {
                    self.unreachable(&error)
                }
            })?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| self.unreachable(&error))?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, &self.authority);
        if let Some(key) = &self.api_key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Bytes::from(body.to_string())
            }
            None => Bytes::new(),
        };
        let request = request
            .body(Full::new(body))
            .map_err(|error| CliError::Usage(error.to_string()))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| self.unreachable(&error))?;
        let status = response.status();
        let body = Limited::new(response.into_body(), MAX_RESPONSE_LEN)
            .collect()
            .await
            .map_err(|error| self.unreachable(&error))?
            .to_bytes();
        if status.is_success() {
            Ok(body)
        } else {
            Err(api_error(status, &body))
        }
    }

    async fn json(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, CliError> {
        let body = self.call(method, path, body).await?;
        serde_json::from_slice(&body)
            .map_err(|error| CliError::Usage(format!("the host answered with bad JSON: {error}")))
    }
}

/// The host's `{ "error": { "code", "message" } }`, or the status alone.
fn api_error(status: StatusCode, body: &[u8]) -> CliError {
    let envelope: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let field = |name: &str| envelope["error"][name].as_str().map(str::to_owned);
    CliError::Api {
        status: status.as_u16(),
        code: field("code").unwrap_or_else(|| "http_error".to_owned()),
        message: field("message").unwrap_or_else(|| status.to_string()),
    }
}

async fn ls(client: &Client) -> Result<(), CliError> {
    let seats: Vec<SeatInfo> = serde_json::from_value(
        client.json(Method::GET, "/v1/seats", None).await?,
    )
    .map_err(|error| CliError::Usage(format!("the host answered with bad seats: {error}")))?;
    print!("{}", seat_table(&seats));
    Ok(())
}

/// Seats as a table, one per line.
fn seat_table(seats: &[SeatInfo]) -> String {
    if seats.is_empty() {
        return "No seats.\n".to_owned();
    }
    let rows: Vec<[String; 5]> = seats
        .iter()
        .map(|seat| {
            [
                seat.id.to_string(),
                json!(seat.status).as_str().unwrap_or_default().to_owned(),
                json!(seat.mode).as_str().unwrap_or_default().to_owned(),
                seat.spec.image.clone(),
                format!("{}x{}", seat.spec.viewport.width, seat.spec.viewport.height),
            ]
        })
        .collect();
    let header = ["ID", "STATUS", "MODE", "IMAGE", "VIEWPORT"].map(str::to_owned);
    let mut widths = header.clone().map(|cell| cell.len());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }
    let mut table = String::new();
    for row in std::iter::once(&header).chain(&rows) {
        let line: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        table.push_str(line.join("  ").trim_end());
        table.push('\n');
    }
    table
}

// ---- Doctor -------------------------------------------------------------------

/// One line of `hotseat doctor`.
fn check(ok: bool, what: &str, detail: &str) {
    let mark = if ok { "ok" } else { "--" };
    println!("[{mark}] {what}: {detail}");
}

fn on_path(program: &Path) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

/// Where `program` runs from: itself when it is a path, else from `PATH`.
fn find_program(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        program.is_file().then(|| program.to_owned())
    } else {
        on_path(program)
    }
}

/// Checks that `program` can run, by its `what`.
fn check_program(what: &str, program: &Path) -> bool {
    let found = find_program(program);
    let detail = found.as_ref().map_or_else(
        || format!("{} not found", program.display()),
        |path| path.display().to_string(),
    );
    check(found.is_some(), what, &detail);
    found.is_some()
}

/// What `doctor` says of a default path the first `hotseat up` downloads.
fn will_download(path: &Path) -> String {
    format!("will download on first `hotseat up` ({})", path.display())
}

/// Checks the root file system the `kind` driver boots: `given` with
/// `--rootfs`, or the default `rootfs`, downloaded when it isn't there.
fn check_rootfs(kind: DriverKind, given: Option<&Path>, rootfs: &Path) -> bool {
    if assets::will_download(given, rootfs) {
        check(true, "Root file system", &will_download(rootfs));
        return true;
    }
    let tree = rootfs.join(GUEST_PATH.trim_start_matches('/')).is_file();
    let (ready, build) = match kind {
        DriverKind::Firecracker => (rootfs.is_file(), "--format=squashfs"),
        DriverKind::Libkrun => (
            rootfs.is_file() || tree,
            "--format=squashfs or --format=dir",
        ),
        DriverKind::Gvisor => (tree, "--format=dir"),
    };
    let detail = if ready {
        rootfs.display().to_string()
    } else {
        format!(
            "{} is no Seat root file system for {kind}; build one with image/rootfs/build.sh \
             {build} and pass --rootfs",
            rootfs.display()
        )
    };
    check(ready, "Root file system", &detail);
    ready
}

/// Checks the kernel Firecracker boots: `given` with `--kernel`, or the
/// default, which the `kind` driver downloads when it is Firecracker's.
fn check_kernel(kind: DriverKind, given: Option<&Path>, kernel: &Path) -> bool {
    if kind == DriverKind::Firecracker && assets::will_download(given, kernel) {
        check(true, "Kernel", &will_download(kernel));
        return true;
    }
    let ready = kernel.is_file();
    let detail = if ready {
        kernel.display().to_string()
    } else {
        format!(
            "{} not found; build one with image/kernel/build.sh and pass --kernel",
            kernel.display()
        )
    };
    check(ready, "Kernel", &detail);
    ready
}

fn doctor(sandbox: &SandboxArgs) -> Result<(), CliError> {
    let os = std::env::consts::OS;
    check(
        matches!(os, "linux" | "macos"),
        "Host",
        &format!("{os} on {}", std::env::consts::ARCH),
    );
    let driver = DriverKind::detect();
    match &driver {
        Ok(kind) => check(true, "Driver", kind.name()),
        Err(error) => check(false, "Driver", &error.to_string()),
    }
    let Ok(kind) = driver else {
        return Err(CliError::NotReady);
    };
    let config = sandbox.config(kind);
    let mut firecracker_ready = false;
    let mut gvisor_ready = false;
    if os == "linux" {
        let kvm = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm");
        let kvm_ready = match kvm {
            Ok(_) => {
                check(true, "/dev/kvm", "readable and writable");
                true
            }
            Err(error) => {
                check(false, "/dev/kvm", &error.to_string());
                false
            }
        };
        let firecracker = check_program("firecracker", &config.firecracker_bin);
        let kernel = check_kernel(kind, sandbox.kernel.as_deref(), &config.kernel);
        // Firecracker formats each Seat's home disk with it.
        let mkfs = kind != DriverKind::Firecracker
            || check_program(
                "mkfs.ext4",
                &firecracker::FirecrackerConfig::new(&config).mkfs_bin,
            );
        firecracker_ready = kvm_ready && firecracker && kernel && mkfs;
        gvisor_ready = check_program("runsc", &config.runsc_bin);
    }
    let libkrun = libkrun::probe_in(Some(&config.data_dir));
    match &libkrun {
        LibkrunStatus::Available(path) => check(true, "libkrun", &path.display().to_string()),
        LibkrunStatus::Missing { .. } => check(
            false,
            "libkrun",
            &format!("not found; {}", libkrun::INSTALL_GUIDANCE),
        ),
    }
    let rootfs = check_rootfs(kind, sandbox.rootfs.as_deref(), &config.rootfs);
    let needs_download = assets::will_download(sandbox.rootfs.as_deref(), &config.rootfs)
        || (kind == DriverKind::Firecracker
            && assets::will_download(sandbox.kernel.as_deref(), &config.kernel));
    let downloader = !needs_download || check_program("curl", Path::new("curl"));
    let ready = rootfs
        && downloader
        && match kind {
            DriverKind::Firecracker => firecracker_ready,
            DriverKind::Gvisor => gvisor_ready,
            DriverKind::Libkrun => matches!(libkrun, LibkrunStatus::Available(_)),
        };
    if ready {
        println!("Ready: `hotseat up` starts a Seat.");
        Ok(())
    } else {
        Err(CliError::NotReady)
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;
    use hotseat_proto::{SeatMode, SeatStatus};

    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_driver_listen_address_and_api_key() {
        let cli = Cli::try_parse_from([
            "hotseat",
            "serve",
            "--listen",
            "0.0.0.0:8080",
            "--driver",
            "gvisor",
            "--api-key",
            "k",
        ])
        .expect("parses");
        assert!(matches!(
            cli.command,
            Command::Serve { listen, driver: Some(DriverKind::Gvisor), api_key: Some(key), .. }
                if listen.port() == 8080 && key == "k"
        ));
        assert!(Cli::try_parse_from(["hotseat", "up", "--driver", "docker"]).is_err());
    }

    #[test]
    fn parses_every_subcommand() {
        let up = Cli::try_parse_from([
            "hotseat",
            "up",
            "--no-open",
            "--reduced-motion",
            "--lock-theme",
            "--rootfs",
            "/r",
        ])
        .expect("up");
        assert!(matches!(
            up.command,
            Command::Up {
                no_open: true,
                reduced_motion: true,
                lock_theme: true,
                sandbox: SandboxArgs { rootfs: Some(ref path), .. },
                ..
            } if path == Path::new("/r")
        ));
        let ls =
            Cli::try_parse_from(["hotseat", "ls", "--host", "http://10.0.0.2:7420"]).expect("ls");
        assert!(
            matches!(ls.command, Command::Ls { host: HostArgs { ref host, .. } } if host == "http://10.0.0.2:7420")
        );
        let mcp = Cli::try_parse_from(["hotseat", "mcp", "--seat", "seat_1", "--api-key", "k"])
            .expect("mcp");
        assert!(matches!(
            mcp.command,
            Command::Mcp { seat: Some(ref seat), host: HostArgs { api_key: Some(ref key), .. } }
                if seat.to_string() == "seat_1" && key == "k"
        ));
        assert!(Cli::try_parse_from(["hotseat", "mcp", "--seat", "../x"]).is_err());
        let open = Cli::try_parse_from(["hotseat", "open", "seat_1", "--no-open"]).expect("open");
        assert!(matches!(open.command, Command::Open { no_open: true, .. }));
        for args in [
            &["hotseat", "rm", "seat_1"][..],
            &["hotseat", "pause", "seat_1"],
            &["hotseat", "resume", "seat_1"],
            &["hotseat", "doctor"],
            &["hotseat", "image", "build"],
            &["hotseat", "snapshot", "build", "--out", "/golden"],
            &[
                "hotseat",
                "_krun-vm",
                "--root",
                "/r",
                "--socket",
                "/s",
                "--egress-socket",
                "/e",
                "--vcpus",
                "2",
                "--memory-mb",
                "1024",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
    }

    #[test]
    fn only_commands_run_at_a_terminal_check_for_updates() {
        let check_dir = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).expect("parses");
            update_check_dir(&cli.command)
        };
        for args in [
            &["hotseat", "up"][..],
            &["hotseat", "serve"],
            &["hotseat", "ls"],
            &["hotseat", "open", "seat_1"],
            &["hotseat", "pause", "seat_1"],
            &["hotseat", "resume", "seat_1"],
            &["hotseat", "rm", "seat_1"],
            &["hotseat", "doctor"],
        ] {
            assert!(check_dir(args).is_some(), "{args:?}");
        }
        for args in [
            &["hotseat", "mcp"][..],
            &["hotseat", "update"],
            &["hotseat", "update", "--check"],
            &["hotseat", "image", "build"],
            &["hotseat", "snapshot", "build", "--out", "/golden"],
            &[
                "hotseat",
                "_krun-vm",
                "--root",
                "/r",
                "--socket",
                "/s",
                "--egress-socket",
                "/e",
                "--vcpus",
                "1",
                "--memory-mb",
                "512",
            ],
        ] {
            assert_eq!(check_dir(args), None, "{args:?}");
        }
        assert_eq!(
            check_dir(&["hotseat", "up", "--data-dir", "/data"]),
            Some(PathBuf::from("/data"))
        );
    }

    #[test]
    fn update_takes_a_release_tag_or_checks() {
        let cli = Cli::try_parse_from(["hotseat", "update", "--version", "0.2.0"]).expect("parses");
        assert!(matches!(
            cli.command,
            Command::Update { version: Some(ref tag), check: false, .. } if tag == "v0.2.0"
        ));
        assert!(Cli::try_parse_from(["hotseat", "update", "--check"]).is_ok());
        assert!(Cli::try_parse_from(["hotseat", "update", "--version", "../x"]).is_err());
        assert!(
            Cli::try_parse_from(["hotseat", "update", "--check", "--version", "v1.0.0"]).is_err()
        );
    }

    #[test]
    fn each_driver_boots_from_the_data_directory_by_default() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).expect("parses");
            let Command::Doctor { sandbox } = cli.command else {
                panic!("doctor");
            };
            sandbox
        };
        let sandbox = parse(&["hotseat", "doctor", "--data-dir", "/data"]);
        let images = assets::default_images_dir(Path::new("/data"), env!("CARGO_PKG_VERSION"));
        let firecracker = sandbox.config(DriverKind::Firecracker);
        assert_eq!(firecracker.rootfs, images.join("rootfs.squashfs"));
        assert_eq!(firecracker.kernel, images.join("vmlinux"));
        assert_eq!(firecracker.firecracker_bin, Path::new("firecracker"));
        let gvisor = sandbox.config(DriverKind::Gvisor);
        assert_eq!(gvisor.rootfs, images.join("rootfs"));
        assert_eq!(gvisor.runsc_bin, Path::new("runsc"));
        // Profiles, snapshots and libkrun stay in the data directory itself.
        assert_eq!(gvisor.data_dir, Path::new("/data"));

        // A release's images have a directory of their own; a development
        // build's are where `image/rootfs/build.sh` puts them.
        assert_eq!(
            assets::default_images_dir(Path::new("/data"), "0.1.0"),
            Path::new("/data/releases/v0.1.0")
        );
        assert_eq!(
            assets::default_images_dir(Path::new("/data"), "0.0.0"),
            Path::new("/data")
        );

        let sandbox = parse(&[
            "hotseat",
            "doctor",
            "--rootfs",
            "/r.squashfs",
            "--kernel",
            "/k",
            "--firecracker-bin",
            "/opt/fc",
            "--runsc-bin",
            "/opt/runsc",
        ]);
        let config = sandbox.config(DriverKind::Firecracker);
        assert_eq!(
            (
                config.rootfs.as_path(),
                config.kernel.as_path(),
                config.firecracker_bin.as_path(),
                config.runsc_bin.as_path()
            ),
            (
                Path::new("/r.squashfs"),
                Path::new("/k"),
                Path::new("/opt/fc"),
                Path::new("/opt/runsc")
            )
        );
        assert!(Cli::try_parse_from(["hotseat", "snapshot", "build"]).is_err());
    }

    #[test]
    fn refuses_invalid_seat_ids() {
        assert!(Cli::try_parse_from(["hotseat", "open", "seat_1"]).is_ok());
        assert!(Cli::try_parse_from(["hotseat", "rm", "../seat"]).is_err());
    }

    #[test]
    fn hosts_are_plain_http_addresses() {
        let client = |host: &str| {
            Client::new(&HostArgs {
                host: host.to_owned(),
                api_key: None,
            })
        };
        let local = client("http://127.0.0.1:7420/").expect("valid");
        assert_eq!(
            (local.base.as_str(), local.authority.as_str()),
            ("http://127.0.0.1:7420", "127.0.0.1:7420")
        );
        assert_eq!(
            client("http://seats.internal").expect("valid").authority,
            "seats.internal:80"
        );
        assert_eq!(
            client("http://[::1]:7420").expect("valid").authority,
            "[::1]:7420"
        );
        for bad in [
            "https://seats.example",
            "127.0.0.1:7420",
            "http://",
            "http://h:1/v1",
            "http://user@h:1",
            "http://h:1?x",
            "http://h:1#x",
            "http://h :1",
            "http://h:port",
            "http://h:",
            "http://h:70000",
            "http://:7420",
        ] {
            assert!(matches!(client(bad), Err(CliError::Usage(_))), "{bad}");
        }
    }

    #[test]
    fn an_empty_api_key_is_refused() {
        for empty in ["", "  "] {
            assert!(matches!(
                checked_api_key(Some(empty.to_owned())),
                Err(CliError::Usage(message)) if message == "--api-key must not be empty"
            ));
        }
        assert_eq!(
            checked_api_key(Some("k".to_owned())).ok(),
            Some(Some("k".to_owned()))
        );
        assert_eq!(checked_api_key(None).ok(), Some(None));
    }

    #[test]
    fn a_vm_needs_a_vcpu_memory_and_its_egress_socket() {
        let vm = |vcpus: &str, memory: &str| {
            Cli::try_parse_from([
                "hotseat",
                "_krun-vm",
                "--root",
                "/r",
                "--socket",
                "/s",
                "--egress-socket",
                "/e",
                "--vcpus",
                vcpus,
                "--memory-mb",
                memory,
            ])
        };
        let parsed = vm("1", "256").expect("parses");
        assert!(matches!(
            parsed.command,
            Command::KrunVm {
                ref socket,
                ref egress_socket,
                vcpus: 1,
                memory_mb: 256,
                shared_root: false,
                disk: None,
                persistent_disk: false,
                ..
            } if socket == Path::new("/s") && egress_socket == Path::new("/e")
        ));
        let with_disk = Cli::try_parse_from([
            "hotseat",
            "_krun-vm",
            "--root",
            "/r",
            "--socket",
            "/s",
            "--egress-socket",
            "/e",
            "--vcpus",
            "1",
            "--memory-mb",
            "256",
            "--shared-root",
            "--disk",
            "/path/to/data.ext4",
            "--persistent-disk",
        ])
        .expect("parses");
        assert!(matches!(
            with_disk.command,
            Command::KrunVm { shared_root: true, disk: Some(ref disk), persistent_disk: true, .. }
                if disk == Path::new("/path/to/data.ext4")
        ));
        // Only a disk can be persistent.
        assert!(
            Cli::try_parse_from([
                "hotseat",
                "_krun-vm",
                "--root",
                "/r",
                "--socket",
                "/s",
                "--egress-socket",
                "/e",
                "--vcpus",
                "1",
                "--memory-mb",
                "256",
                "--persistent-disk",
            ])
            .is_err()
        );
        assert!(vm("0", "256").is_err());
        assert!(vm("1", "0").is_err());
        assert!(
            Cli::try_parse_from([
                "hotseat",
                "_krun-vm",
                "--root",
                "/r",
                "--socket",
                "/s",
                "--vcpus",
                "1",
                "--memory-mb",
                "256",
            ])
            .is_err()
        );
    }

    #[test]
    fn up_takes_an_egress_policy() {
        let up = |args: &[&str]| {
            Cli::try_parse_from([&["hotseat", "up"], args].concat()).map(|cli| match cli.command {
                Command::Up { egress, .. } => egress,
                _ => panic!("up"),
            })
        };
        let allowlist = |hosts: &[&str]| EgressPolicy::Allowlist {
            hosts: hosts.iter().map(|&host| host.to_owned()).collect(),
        };
        assert_eq!(up(&[]).expect("parses"), EgressPolicy::Deny);
        for (value, policy) in [
            ("deny", EgressPolicy::Deny),
            ("DENY", EgressPolicy::Deny),
            ("allow", EgressPolicy::Allow),
            ("Allow", EgressPolicy::Allow),
            ("github.com", allowlist(&["github.com"])),
            (
                "github.com, *.openai.com ,203.0.113.0/24",
                allowlist(&["github.com", "*.openai.com", "203.0.113.0/24"]),
            ),
        ] {
            assert_eq!(up(&["--egress", value]).expect(value), policy, "{value}");
        }
        for value in [
            "",
            " ",
            "*",
            "github.com,",
            ",github.com",
            "a,,b",
            "*.com",
            "0.0.0.0/0",
        ] {
            let error = up(&["--egress", value]).expect_err(value).to_string();
            assert!(error.contains("give deny, allow"), "{value:?}: {error}");
        }
    }

    #[test]
    fn only_viewer_tokens_go_into_the_viewers_address() {
        assert!(is_token("eyJzZWF0SWQiOiJzIn0.c2ln-_"));
        for bad in ["", "a&b", "a b", "a#b", "a/b"] {
            assert!(!is_token(bad), "{bad}");
        }
    }

    #[test]
    fn seats_print_as_an_aligned_table() {
        let seat = SeatInfo {
            id: "seat_0123".parse().expect("id"),
            status: SeatStatus::Running,
            mode: SeatMode::Human,
            spec: SeatSpec::default(),
        };
        assert_eq!(
            seat_table(&[seat]),
            "ID         STATUS   MODE   IMAGE            VIEWPORT\n\
             seat_0123  running  human  hotseat/default  1440x900\n"
        );
        assert_eq!(seat_table(&[]), "No seats.\n");
    }

    #[test]
    fn errors_read_the_hosts_envelope() {
        let error = api_error(
            StatusCode::CONFLICT,
            br#"{"error":{"code":"seat_in_human_mode","message":"a person drives the Seat"}}"#,
        );
        assert_eq!(
            error.to_string(),
            "a person drives the Seat (seat_in_human_mode, HTTP 409)"
        );
        assert_eq!(
            api_error(StatusCode::BAD_GATEWAY, b"<html>").to_string(),
            "502 Bad Gateway (http_error, HTTP 502)"
        );
    }

    #[test]
    fn up_listens_only_where_asked() {
        let up = |args: &[&str]| match Cli::try_parse_from(args).expect("parses").command {
            Command::Up { listen, .. } => listen,
            _ => panic!("up"),
        };
        assert_eq!(up(&["hotseat", "up"]), None);
        assert_eq!(
            up(&["hotseat", "up", "--listen", "127.0.0.1:0"]),
            Some("127.0.0.1:0".parse().expect("address"))
        );
        assert_eq!(format!("http://{DEFAULT_LISTEN}"), DEFAULT_HOST);
    }

    /// What a stand-in host was asked.
    #[derive(Debug, Default)]
    struct Asked {
        seats_created: usize,
        authorization: Vec<String>,
        token_ttls: Vec<Value>,
        seat_specs: Vec<Value>,
    }

    /// A stand-in Hotseat host running Seats with `driver`, on a free port.
    async fn fake_host(driver: &'static str) -> (SocketAddr, Arc<std::sync::Mutex<Asked>>) {
        use axum::extract::State;
        use axum::routing::{get, post};

        type Shared = Arc<std::sync::Mutex<Asked>>;
        let asked = Shared::default();
        let record = |asked: &Shared, headers: &axum::http::HeaderMap| {
            if let Some(value) = headers.get(header::AUTHORIZATION) {
                let value = value.to_str().expect("ascii").to_owned();
                asked.lock().expect("lock").authorization.push(value);
            }
        };
        let router = axum::Router::new()
            .route(
                "/v1/health",
                get(move || async move {
                    axum::Json(json!({ "status": "ok", "driver": driver, "seats": 0 }))
                }),
            )
            .route(
                "/v1/seats",
                post(
                    move |State(asked): State<Shared>,
                          headers: axum::http::HeaderMap,
                          axum::Json(spec): axum::Json<Value>| async move {
                        record(&asked, &headers);
                        let mut asked = asked.lock().expect("lock");
                        asked.seats_created += 1;
                        asked.seat_specs.push(spec);
                        drop(asked);
                        let seat = SeatInfo {
                            id: "seat_42".parse().expect("id"),
                            status: SeatStatus::Running,
                            mode: SeatMode::Agent,
                            spec: SeatSpec::default(),
                        };
                        (StatusCode::CREATED, axum::Json(seat))
                    },
                ),
            )
            .route(
                "/v1/seats/{id}/viewer-tokens",
                post(
                    move |State(asked): State<Shared>,
                          headers: axum::http::HeaderMap,
                          axum::Json(body): axum::Json<Value>| async move {
                        record(&asked, &headers);
                        asked
                            .lock()
                            .expect("lock")
                            .token_ttls
                            .push(body["ttlSeconds"].clone());
                        axum::Json(json!({ "token": "tok.sig" }))
                    },
                ),
            )
            .with_state(Arc::clone(&asked));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, router).await });
        (addr, asked)
    }

    /// An address nothing listens on.
    async fn closed_port() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        listener.local_addr().expect("address")
    }

    /// `up`'s arguments, serving on `listen` when given.
    fn up_args(
        listen: Option<SocketAddr>,
        driver: Option<DriverKind>,
        overrides: &'static [&'static str],
    ) -> UpArgs<'static> {
        UpArgs {
            listen,
            driver,
            api_key: None,
            overrides,
            spec: SeatSpec::default(),
        }
    }

    /// A stand-in for anything answering `GET /v1/health` with `health`.
    async fn health_answering(health: Value) -> SocketAddr {
        use axum::routing::get;

        let router = axum::Router::new().route(
            "/v1/health",
            get(move || {
                let health = health.clone();
                async move { axum::Json(health) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = listener.local_addr().expect("address");
        tokio::spawn(async move { axum::serve(listener, router).await });
        addr
    }

    #[tokio::test]
    async fn up_starts_its_seat_on_the_host_already_running() {
        let (addr, asked) = fake_host("libkrun").await;
        let plan = plan_up(
            &up_args(None, Some(DriverKind::Libkrun), &[]),
            addr,
            Some("k"),
        )
        .await
        .expect("plans");
        let UpPlan::Attach(client) = plan else {
            panic!("attaches, got {plan:?}");
        };
        let egress = EgressPolicy::Allowlist {
            hosts: vec!["github.com".to_owned(), "*.openai.com".to_owned()],
        };
        let spec = SeatSpec {
            egress,
            ..SeatSpec::default()
        };
        let (id, url) = client.start_seat(&spec).await.expect("starts");
        assert_eq!(id.to_string(), "seat_42");
        assert_eq!(url, format!("http://{addr}/viewer/seat_42#token=tok.sig"));
        client
            .start_seat(&SeatSpec {
                egress: EgressPolicy::Allow,
                ..SeatSpec::default()
            })
            .await
            .expect("starts");
        let asked = asked.lock().expect("lock");
        assert_eq!(asked.seats_created, 2);
        let egress: Vec<&Value> = asked
            .seat_specs
            .iter()
            .map(|spec| &spec["egress"])
            .collect();
        assert_eq!(
            egress,
            [
                &json!({ "policy": "allowlist", "hosts": ["github.com", "*.openai.com"] }),
                &json!({ "policy": "allow" }),
            ]
        );
        assert_eq!(
            serde_json::from_value::<SeatSpec>(asked.seat_specs[0].clone()).expect("a spec"),
            spec
        );
        assert_eq!(asked.authorization, ["Bearer k"; 4]);
        // A person's viewer lasts as long as a token may; the host
        // disconnects it when idle.
        assert_eq!(asked.token_ttls, vec![json!(MAX_TTL_SECONDS); 2]);
    }

    /// Runs each Seat as a guest that says `Ready` and then nothing, until
    /// the test hangs it up, as a VM that dies would.
    #[derive(Default)]
    struct HangUpDriver {
        /// Each guest connection, in the order created or restored: dropping
        /// its sender hangs it up.
        guests: std::sync::Mutex<Vec<Option<std::sync::mpsc::Sender<()>>>>,
    }

    impl HangUpDriver {
        fn hang_up(&self, guest: usize) {
            drop(self.guests.lock().expect("lock")[guest].take());
        }
    }

    struct HangUpSeat {
        transport: hotseat_host::GuestTransport,
        dir: PathBuf,
    }

    #[async_trait::async_trait]
    impl hotseat_host::SeatDriver for HangUpDriver {
        fn kind(&self) -> DriverKind {
            DriverKind::Libkrun
        }

        fn supports_snapshots(&self) -> bool {
            true
        }

        fn supports_egress(&self) -> bool {
            false
        }

        async fn create(
            &self,
            spec: &SeatSpec,
            _egress: &Arc<EgressGuard>,
        ) -> hotseat_host::Result<Box<dyn hotseat_host::RunningSeat>> {
            use std::io::Write as _;
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hs-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir)?;
            let socket = dir.join("guest.sock");
            let listener = std::os::unix::net::UnixListener::bind(&socket)?;
            let ready = hotseat_proto::encode_guest_message(&hotseat_proto::GuestMessage::Ready {
                viewport: spec.viewport,
                mode: SeatMode::Agent,
            })
            .expect("encodes");
            let (sender, until_hung_up) = std::sync::mpsc::channel::<()>();
            self.guests.lock().expect("lock").push(Some(sender));
            std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept()
                    && stream.write_all(&ready).is_ok()
                {
                    let _ = until_hung_up.recv();
                }
            });
            Ok(Box::new(HangUpSeat {
                transport: hotseat_host::GuestTransport::Unix(socket),
                dir,
            }))
        }

        async fn restore(
            &self,
            _snapshot: &Path,
            spec: &SeatSpec,
            egress: &Arc<EgressGuard>,
            _lease: &mut Option<hotseat_host::profiles::ProfileLease>,
        ) -> hotseat_host::Result<Box<dyn hotseat_host::RunningSeat>> {
            self.create(spec, egress).await
        }
    }

    #[async_trait::async_trait]
    impl hotseat_host::RunningSeat for HangUpSeat {
        fn transport(&self) -> &hotseat_host::GuestTransport {
            &self.transport
        }

        async fn pause(&self, _target: &Path) -> hotseat_host::Result<()> {
            Ok(())
        }

        async fn destroy(self: Box<Self>) -> hotseat_host::Result<()> {
            let _ = std::fs::remove_dir_all(&self.dir);
            Ok(())
        }
    }

    /// `up`'s host stops once every Seat on it has stopped or been destroyed,
    /// including after another Seat later stops or a paused Seat resumes and
    /// crashes on its replacement connection.
    #[tokio::test]
    async fn ups_seat_stopping_ends_up_once_nothing_else_runs() {
        let within = Duration::from_secs(20);
        let driver = Arc::new(HangUpDriver::default());
        let manager = SeatManager::new(
            Arc::clone(&driver) as Arc<dyn hotseat_host::SeatDriver>,
            TokenSigner::generate().expect("a signer"),
        )
        .expect("a manager");

        // Guest 0 (`ups`) and guest 1 (`other`): `ups` crashing keeps the
        // original waiter pending while `other` runs, then resolves it once
        // `other` is destroyed.
        let ups = manager
            .create_seat(SeatSpec::default())
            .await
            .expect("starts")
            .id;
        let other = manager
            .create_seat(SeatSpec::default())
            .await
            .expect("starts")
            .id;
        let stopped = manager.wait_until_idle();
        tokio::pin!(stopped);

        driver.hang_up(0);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut stopped)
                .await
                .is_err(),
            "keeps serving while another Seat runs"
        );
        manager.destroy_seat(&other).await.expect("destroys");
        tokio::time::timeout(within, stopped)
            .await
            .expect("original future resolves once the other Seat is destroyed");
        manager.destroy_seat(&ups).await.expect("cleans up");

        // Guest 2 (`first`) and guest 3 (`second`): both crashing resolves
        // the original waiter once the last active Seat drops.
        let first = manager
            .create_seat(SeatSpec::default())
            .await
            .expect("starts")
            .id;
        let second = manager
            .create_seat(SeatSpec::default())
            .await
            .expect("starts")
            .id;
        let stopped = manager.wait_until_idle();
        tokio::pin!(stopped);
        driver.hang_up(2);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut stopped)
                .await
                .is_err(),
            "keeps serving while the second Seat runs"
        );
        driver.hang_up(3);
        tokio::time::timeout(within, stopped)
            .await
            .expect("original future resolves once the second Seat crashes");
        assert_eq!(
            CliError::SeatStopped(first.clone()).to_string(),
            format!("seat {first} stopped")
        );
        manager.destroy_seat(&first).await.expect("cleans up");
        manager.destroy_seat(&second).await.expect("cleans up");

        // Guest 4 (`pausing`) pauses and resumes onto guest 5: the original
        // waiter stays pending while paused and while resumed, then resolves
        // when the replacement guest connection crashes.
        let pausing = manager
            .create_seat(SeatSpec::default())
            .await
            .expect("starts")
            .id;
        let stopped = manager.wait_until_idle();
        tokio::pin!(stopped);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut stopped)
                .await
                .is_err(),
            "watches the initial connection before pause"
        );
        manager.pause_seat(&pausing).await.expect("pauses");
        driver.hang_up(4);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut stopped)
                .await
                .is_err(),
            "stays up while the Seat is paused"
        );
        manager.resume_seat(&pausing).await.expect("resumes");
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut stopped)
                .await
                .is_err(),
            "stays up after the Seat resumes onto a replacement connection"
        );
        driver.hang_up(5);
        tokio::time::timeout(within, stopped)
            .await
            .expect("original future resolves when the resumed connection crashes");
        manager.shutdown_all().await;
    }

    #[tokio::test]
    async fn up_serves_on_its_own_when_no_host_runs_or_an_address_is_given() {
        let closed = closed_port().await;
        assert!(matches!(
            plan_up(&up_args(None, None, &["--rootfs"]), closed, None).await,
            Ok(UpPlan::Serve(addr)) if addr == closed
        ));
        // An address given always gets a host of its own, even with one
        // running at the default.
        let (running, asked) = fake_host("gvisor").await;
        let own: SocketAddr = "127.0.0.1:0".parse().expect("address");
        assert!(matches!(
            plan_up(&up_args(Some(own), None, &["--rootfs"]), running, None).await,
            Ok(UpPlan::Serve(addr)) if addr == own
        ));
        assert_eq!(asked.lock().expect("lock").seats_created, 0);
    }

    #[tokio::test]
    async fn up_refuses_a_running_host_on_another_driver() {
        let (addr, _asked) = fake_host("gvisor").await;
        let refused = plan_up(
            &up_args(None, Some(DriverKind::Firecracker), &[]),
            addr,
            None,
        )
        .await
        .expect_err("refuses");
        assert!(
            refused
                .to_string()
                .contains("runs Seats with gvisor, not firecracker"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn up_refuses_sandbox_flags_a_running_host_cant_take() {
        let (addr, asked) = fake_host("libkrun").await;
        let refused = plan_up(&up_args(None, None, &["--rootfs", "--kernel"]), addr, None)
            .await
            .expect_err("refuses");
        let message = refused.to_string();
        assert!(
            message.contains("already running")
                && message.contains("--rootfs, --kernel")
                && message.contains("--listen <addr>"),
            "{message}"
        );
        assert_eq!(asked.lock().expect("lock").seats_created, 0);
    }

    #[test]
    fn only_sandbox_flags_on_the_command_line_count_as_overrides() {
        let overrides = |args: &[&str]| {
            let matches = Cli::command().try_get_matches_from(args).expect("parses");
            sandbox_overrides(&matches)
        };
        assert_eq!(overrides(&["hotseat", "up"]), Vec::<&str>::new());
        assert_eq!(
            overrides(&[
                "hotseat",
                "up",
                "--rootfs",
                "/r",
                "--runsc-bin",
                "/bin/runsc"
            ]),
            ["--rootfs", "--runsc-bin"]
        );
        assert_eq!(
            overrides(&["hotseat", "up", "--driver", "libkrun", "--no-open"]),
            Vec::<&str>::new()
        );
        // Other commands take their sandbox flags as given.
        assert_eq!(
            overrides(&["hotseat", "serve", "--rootfs", "/r"]),
            Vec::<&str>::new()
        );
    }

    #[tokio::test]
    async fn an_address_in_use_is_named_by_whether_it_was_asked_for() {
        let taken = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds");
        let addr = taken.local_addr().expect("address");
        let in_use = || async {
            CliError::from(
                tokio::net::TcpListener::bind(addr)
                    .await
                    .expect_err("the address is taken"),
            )
        };
        assert_eq!(
            serve_error(in_use().await, addr, true).to_string(),
            format!(
                "{addr} is already in use; stop what serves there, or pass --listen with another \
                 address"
            )
        );
        assert_eq!(
            serve_error(in_use().await, addr, false).to_string(),
            format!(
                "{addr} is in use by something other than a Hotseat host; stop it, or pass \
                 --listen to serve elsewhere"
            )
        );
        assert_eq!(
            serve_error(CliError::NotReady, addr, true).to_string(),
            CliError::NotReady.to_string()
        );
    }

    #[tokio::test]
    async fn only_a_hotseat_health_check_counts_as_a_running_host() {
        let probe = |addr: SocketAddr| async move {
            Client::new(&HostArgs {
                host: format!("http://{addr}"),
                api_key: None,
            })
            .expect("valid")
            .running_driver()
            .await
        };
        for unrelated in [
            json!({ "status": "ok", "driver": "postgres" }),
            json!({ "status": "ok", "driver": "postgres", "seats": 0 }),
            json!({ "status": "ok", "driver": "libkrun" }),
            json!({ "status": "ok", "driver": "libkrun", "seats": "none" }),
            json!({ "status": "down", "driver": "libkrun", "seats": 0 }),
        ] {
            let addr = health_answering(unrelated.clone()).await;
            assert_eq!(probe(addr).await, None, "{unrelated}");
        }
        let addr =
            health_answering(json!({ "status": "ok", "driver": "gvisor", "seats": 2 })).await;
        assert_eq!(probe(addr).await, Some(DriverKind::Gvisor));
    }

    #[test]
    fn rust_log_names_levels_for_targets() {
        use tracing::Level;

        let guest = log_filter(Some("hotseat_guest=debug"));
        assert!(guest.would_enable("hotseat_guest", &Level::DEBUG));
        assert!(!guest.would_enable("hotseat_guest", &Level::TRACE));
        assert!(
            guest.would_enable("hotseat_host", &Level::INFO),
            "the rest at info"
        );
        assert!(!guest.would_enable("hyper", &Level::DEBUG));

        let mixed = log_filter(Some("warn,hotseat_guest=trace"));
        assert!(mixed.would_enable("hotseat_guest", &Level::TRACE));
        assert!(!mixed.would_enable("hotseat_host", &Level::INFO));

        let all = log_filter(Some(" debug "));
        assert!(all.would_enable("hyper", &Level::DEBUG));

        for unset in [None, Some(""), Some("not a level=nope")] {
            let default = log_filter(unset);
            assert!(
                default.would_enable("hotseat_host", &Level::INFO),
                "{unset:?}"
            );
            assert!(
                !default.would_enable("hotseat_guest", &Level::DEBUG),
                "{unset:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_host_that_isnt_running_is_named_plainly() {
        let closed = closed_port().await;
        let client = Client::new(&HostArgs {
            host: format!("http://{closed}"),
            api_key: None,
        })
        .expect("valid");
        let error = client
            .call(Method::GET, "/v1/seats", None)
            .await
            .expect_err("nothing listens");
        assert_eq!(
            error.to_string(),
            format!(
                "no Hotseat host is running at http://{closed}; start one with `hotseat up` or \
                 `hotseat serve`"
            )
        );
        assert!(client.running_driver().await.is_none());
    }

    #[tokio::test]
    async fn start_seat_deletes_the_new_seat_when_the_viewer_token_fails() {
        use axum::extract::Path as AxumPath;
        use axum::routing::{delete, post};
        use std::sync::{Arc, Mutex};

        async fn run_case(seat_id: &SeatId, delete_status: StatusCode) -> (CliError, Vec<String>) {
            let deleted: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let deleted_route = Arc::clone(&deleted);
            let created = SeatInfo {
                id: seat_id.clone(),
                status: SeatStatus::Running,
                mode: SeatMode::Human,
                spec: SeatSpec::default(),
            };
            let app = axum::Router::new()
                .route(
                    "/v1/seats",
                    post(move || {
                        let body = serde_json::to_string(&created).expect("json");
                        async move { (StatusCode::CREATED, body) }
                    }),
                )
                .route(
                    "/v1/seats/{id}/viewer-tokens",
                    post(|| async {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            r#"{"error":{"code":"token_error","message":"signing failed"}}"#,
                        )
                    }),
                )
                .route(
                    "/v1/seats/{id}",
                    delete(move |AxumPath(id): AxumPath<String>| {
                        let deleted = Arc::clone(&deleted_route);
                        async move {
                            deleted.lock().expect("lock").push(id);
                            delete_status
                        }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("binds");
            let addr = listener.local_addr().expect("addr");
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let client = Client::new(&HostArgs {
                host: format!("http://{addr}"),
                api_key: None,
            })
            .expect("valid");
            let error = client
                .start_seat(&SeatSpec::default())
                .await
                .expect_err("token fails");
            server.abort();
            let removed = deleted.lock().expect("lock").clone();
            (error, removed)
        }

        let seat_id: SeatId = "seat_tokenfail".parse().expect("id");
        let (error, removed) = run_case(&seat_id, StatusCode::NO_CONTENT).await;
        assert!(error.to_string().contains("signing failed"), "{error}");
        assert_eq!(removed, vec![seat_id.as_str().to_owned()]);

        let (error, _) = run_case(&seat_id, StatusCode::INTERNAL_SERVER_ERROR).await;
        assert!(
            error.to_string().contains(&format!("hotseat rm {seat_id}")),
            "{error}"
        );
    }

    #[test]
    fn unbuilt_commands_report_not_implemented() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let error = runtime
            .block_on(run(
                Command::Image {
                    command: BuildCommand::Build,
                },
                &[],
            ))
            .expect_err("not built yet");
        assert_eq!(
            error.to_string(),
            "`hotseat image build` is not implemented yet"
        );
    }
}
