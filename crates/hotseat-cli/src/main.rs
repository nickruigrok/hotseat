//! `hotseat`: the one binary people install to run, open and manage Seats.

// The CLI's output is its interface; libraries log through `tracing`.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use clap::{Parser, Subcommand};
use hotseat_host::api::{self, ApiConfig};
use hotseat_host::driver::libkrun::{self, KrunVm, LibkrunStatus};
use hotseat_host::driver::open_driver;
use hotseat_host::tokens::DEFAULT_TTL_SECONDS;
use hotseat_host::{DriverKind, HostError, SeatManager, TokenSigner, ViewerScope};
use hotseat_proto::{SeatId, SeatInfo, SeatSpec};
use http_body_util::{BodyExt, Full, Limited};
use hyper::http::uri::Authority;
use hyper::{Method, Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};

/// The host `ls`, `open`, `rm`, `pause` and `resume` talk to by default.
const DEFAULT_HOST: &str = "http://127.0.0.1:7420";
/// The largest answer the CLI reads from a host: 4 MiB.
const MAX_RESPONSE_LEN: usize = 4 * 1024 * 1024;
/// How long a host has to answer, connecting included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The desktop runtime for AI agents.
#[derive(Debug, Parser)]
#[command(name = "hotseat", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Where Seats boot from.
#[derive(Debug, Clone, clap::Args)]
struct RootfsArgs {
    /// The Seat root file system: a directory built by
    /// `image/rootfs/build.sh --format=dir`.
    #[arg(long, env = "HOTSEAT_ROOTFS")]
    rootfs: Option<PathBuf>,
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
        rootfs: RootfsArgs,
    },
    /// Start a Seat and open it in the browser.
    Up {
        /// The sandbox to run the Seat in: firecracker, libkrun or gvisor.
        #[arg(long)]
        driver: Option<DriverKind>,
        #[command(flatten)]
        rootfs: RootfsArgs,
        /// The address to serve the Seat on; a free port by default.
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: SocketAddr,
        /// Print the viewer's address instead of opening the browser.
        #[arg(long)]
        no_open: bool,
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
    /// Check that this machine can run Seats.
    Doctor {
        #[command(flatten)]
        rootfs: RootfsArgs,
    },
    /// Build Seat images.
    Image {
        #[command(subcommand)]
        command: BuildCommand,
    },
    /// Build golden snapshots.
    Snapshot {
        #[command(subcommand)]
        command: BuildCommand,
    },
    /// Run one libkrun VM in this process; the libkrun driver starts it.
    #[command(name = "_krun-vm", hide = true)]
    KrunVm {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        socket: PathBuf,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..))]
        vcpus: u8,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        memory_mb: u32,
    },
}

#[derive(Debug, Subcommand)]
enum BuildCommand {
    /// Build it.
    Build,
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
    #[error("{message} ({code}, HTTP {status})")]
    Api {
        status: u16,
        code: String,
        message: String,
    },
    #[error("this machine can't run Seats yet; see the checks above")]
    NotReady,
}

/// The driver to run Seats with: the one asked for, or the host's best.
/// Resolved before anything else, so a host no driver runs on hears so first.
fn resolve_driver(driver: Option<DriverKind>) -> Result<DriverKind, HostError> {
    driver.map_or_else(DriverKind::detect, Ok)
}

/// The root file system: the one asked for, or the default place.
fn resolve_rootfs(rootfs: &RootfsArgs) -> PathBuf {
    rootfs.rootfs.clone().unwrap_or_else(|| {
        // An empty variable is unset, as the XDG Base Directory spec has it.
        std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|home| !home.is_empty())
                    .map(|home| Path::new(&home).join(".local/share"))
            })
            .unwrap_or_default()
            .join("hotseat/rootfs")
    })
}

fn main() -> ExitCode {
    let command = Cli::parse().command;
    let result = match command {
        // Never returns on success: the process becomes the VM.
        Command::KrunVm {
            root,
            socket,
            vcpus,
            memory_mb,
        } => libkrun::enter_vm(&KrunVm {
            root,
            socket,
            vcpus,
            memory_mb,
        })
        .map(|_| ())
        .map_err(CliError::from),
        command => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(CliError::from)
            .and_then(|runtime| runtime.block_on(run(command))),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hotseat: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> Result<(), CliError> {
    match command {
        Command::Serve {
            listen,
            driver,
            api_key,
            rootfs,
        } => serve(listen, driver, api_key, &rootfs).await,
        Command::Up {
            driver,
            rootfs,
            listen,
            no_open,
        } => up(listen, driver, &rootfs, no_open).await,
        Command::Ls { host } => ls(&Client::new(&host)?).await,
        Command::Open { id, host, no_open } => {
            let client = Client::new(&host)?;
            let token = client
                .json(
                    Method::POST,
                    &format!("/v1/seats/{id}/viewer-tokens"),
                    Some(json!({ "mode": "human" })),
                )
                .await?;
            // The token goes into a URL as is, so it must be one.
            let token = token["token"]
                .as_str()
                .filter(|token| is_token(token))
                .ok_or_else(|| CliError::Usage("the host answered without a token".to_owned()))?;
            show_viewer(
                &format!("{}/viewer/{id}#token={token}", client.base),
                no_open,
            );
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
        Command::Doctor { rootfs } => doctor(&resolve_rootfs(&rootfs)),
        Command::Image { .. } => Err(CliError::NotYetImplemented {
            command: "image build",
        }),
        Command::Snapshot { .. } => Err(CliError::NotYetImplemented {
            command: "snapshot build",
        }),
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
}

async fn start_host(
    listen: SocketAddr,
    driver: Option<DriverKind>,
    api_key: Option<String>,
    rootfs: &RootfsArgs,
) -> Result<LocalHost, CliError> {
    let api_key = checked_api_key(api_key)?;
    let kind = resolve_driver(driver)?;
    let driver = open_driver(kind, &resolve_rootfs(rootfs))?;
    let manager = Arc::new(SeatManager::new(driver, TokenSigner::generate()?));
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
    })
}

impl LocalHost {
    /// Waits for Ctrl+C or `SIGTERM`, then destroys every Seat and stops.
    async fn run_until_signal(self) -> Result<(), CliError> {
        let signal = shutdown_signal().await;
        // Every Seat goes, even when the signal couldn't be waited for.
        self.stop().await?;
        Ok(signal?)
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

fn init_logging() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}

async fn serve(
    listen: SocketAddr,
    driver: Option<DriverKind>,
    api_key: Option<String>,
    rootfs: &RootfsArgs,
) -> Result<(), CliError> {
    init_logging();
    let host = start_host(listen, driver, api_key, rootfs).await?;
    tracing::info!(address = %host.addr, driver = host.manager.driver_name(), "serving the Seat API");
    host.run_until_signal().await
}

async fn up(
    listen: SocketAddr,
    driver: Option<DriverKind>,
    rootfs: &RootfsArgs,
    no_open: bool,
) -> Result<(), CliError> {
    init_logging();
    let host = start_host(listen, driver, None, rootfs).await?;
    // Ctrl+C while the Seat boots stops it too: the boot is dropped, which
    // kills its VM. However `up` ends, every Seat goes with it.
    let up = tokio::select! {
        opened = open_seat(&host, no_open) => opened.map(|()| true),
        signal = shutdown_signal() => signal.map(|()| false).map_err(CliError::from),
    };
    match up {
        Ok(true) => host.run_until_signal().await,
        Ok(false) => host.stop().await,
        Err(error) => {
            if let Err(stop) = host.stop().await {
                eprintln!("hotseat: {stop}");
            }
            Err(error)
        }
    }
}

/// Starts a Seat on `host` and shows its viewer.
async fn open_seat(host: &LocalHost, no_open: bool) -> Result<(), CliError> {
    let seat = host.manager.create_seat(SeatSpec::default()).await?;
    let token =
        host.manager
            .create_viewer_token(&seat.id, ViewerScope::Human, DEFAULT_TTL_SECONDS)?;
    println!("Seat {} is up. Ctrl+C stops it.", seat.id);
    show_viewer(
        &format!(
            "http://{}/viewer/{}#token={}",
            host.addr, seat.id, token.token
        ),
        no_open,
    );
    Ok(())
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
        tokio::time::timeout(REQUEST_TIMEOUT, self.exchange(method, path, body))
            .await
            .map_err(|_| {
                self.unreachable(&format!(
                    "no answer within {} seconds",
                    REQUEST_TIMEOUT.as_secs()
                ))
            })?
    }

    async fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Bytes, CliError> {
        let stream = tokio::net::TcpStream::connect(&self.authority)
            .await
            .map_err(|error| self.unreachable(&error))?;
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

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

fn doctor(rootfs: &Path) -> Result<(), CliError> {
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
    if os == "linux" {
        let kvm = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm");
        match kvm {
            Ok(_) => check(true, "/dev/kvm", "readable and writable"),
            Err(error) => check(false, "/dev/kvm", &error.to_string()),
        }
        match on_path("runsc") {
            Some(path) => check(true, "runsc", &path.display().to_string()),
            None => check(false, "runsc", "not on PATH"),
        }
    }
    let libkrun = libkrun::probe();
    match &libkrun {
        LibkrunStatus::Available(path) => check(true, "libkrun", &path.display().to_string()),
        LibkrunStatus::Missing { .. } => check(
            false,
            "libkrun",
            &format!("not found; {}", libkrun::INSTALL_GUIDANCE),
        ),
    }
    let guest = rootfs.join(libkrun::GUEST_PATH.trim_start_matches('/'));
    let rootfs_ready = guest.is_file();
    check(
        rootfs_ready,
        "Root file system",
        &if rootfs_ready {
            rootfs.display().to_string()
        } else {
            format!(
                "{} has no {}; build one with image/rootfs/build.sh --format=dir and pass --rootfs",
                rootfs.display(),
                libkrun::GUEST_PATH
            )
        },
    );
    let ready = match driver {
        Ok(DriverKind::Libkrun) => matches!(libkrun, LibkrunStatus::Available(_)) && rootfs_ready,
        Ok(kind) => {
            check(
                false,
                "Driver",
                &HostError::DriverNotImplemented(kind).to_string(),
            );
            false
        }
        Err(_) => false,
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
        let up = Cli::try_parse_from(["hotseat", "up", "--no-open", "--rootfs", "/r"]).expect("up");
        assert!(matches!(
            up.command,
            Command::Up { no_open: true, rootfs: RootfsArgs { rootfs: Some(ref path) }, .. }
                if path == Path::new("/r")
        ));
        let ls =
            Cli::try_parse_from(["hotseat", "ls", "--host", "http://10.0.0.2:7420"]).expect("ls");
        assert!(
            matches!(ls.command, Command::Ls { host: HostArgs { ref host, .. } } if host == "http://10.0.0.2:7420")
        );
        let open = Cli::try_parse_from(["hotseat", "open", "seat_1", "--no-open"]).expect("open");
        assert!(matches!(open.command, Command::Open { no_open: true, .. }));
        for args in [
            &["hotseat", "rm", "seat_1"][..],
            &["hotseat", "pause", "seat_1"],
            &["hotseat", "resume", "seat_1"],
            &["hotseat", "doctor"],
            &["hotseat", "image", "build"],
            &["hotseat", "snapshot", "build"],
            &[
                "hotseat",
                "_krun-vm",
                "--root",
                "/r",
                "--socket",
                "/s",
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
    fn a_vm_needs_a_vcpu_and_memory() {
        let vm = |vcpus: &str, memory: &str| {
            Cli::try_parse_from([
                "hotseat",
                "_krun-vm",
                "--root",
                "/r",
                "--socket",
                "/s",
                "--vcpus",
                vcpus,
                "--memory-mb",
                memory,
            ])
        };
        assert!(vm("1", "256").is_ok());
        assert!(vm("0", "256").is_err());
        assert!(vm("1", "0").is_err());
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
    fn unbuilt_commands_report_not_implemented() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let error = runtime
            .block_on(run(Command::Image {
                command: BuildCommand::Build,
            }))
            .expect_err("not built yet");
        assert_eq!(
            error.to_string(),
            "`hotseat image build` is not implemented yet"
        );
    }
}
