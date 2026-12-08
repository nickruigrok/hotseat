//! `hotseat`: the one binary people install to run, open and manage Seats.

// The CLI's output is its interface; libraries log through `tracing`.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::net::SocketAddr;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use hotseat_host::{DriverKind, HostError};
use hotseat_proto::SeatId;

/// The desktop runtime for AI agents.
#[derive(Debug, Parser)]
#[command(name = "hotseat", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the Seat API over HTTP, WebSocket and MCP.
    Serve {
        /// The address to listen on.
        #[arg(long, default_value = "127.0.0.1:7420")]
        listen: SocketAddr,
        /// The sandbox to run Seats in: firecracker, libkrun or gvisor.
        /// Detected from the host when left out.
        #[arg(long)]
        driver: Option<DriverKind>,
    },
    /// Start a Seat and open it in the browser.
    Up {
        /// The sandbox to run the Seat in: firecracker, libkrun or gvisor.
        #[arg(long)]
        driver: Option<DriverKind>,
    },
    /// List Seats.
    Ls,
    /// Open a Seat's live desktop in the browser.
    Open {
        /// The Seat's id.
        id: SeatId,
    },
    /// Hibernate a Seat to disk.
    Pause {
        /// The Seat's id.
        id: SeatId,
    },
    /// Wake a paused Seat.
    Resume {
        /// The Seat's id.
        id: SeatId,
    },
    /// Destroy a Seat and its disk.
    Rm {
        /// The Seat's id.
        id: SeatId,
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
}

/// The driver to run Seats with: the one asked for, or the host's best.
/// Resolved before anything else, so a host no driver runs on hears so first.
fn resolve_driver(driver: Option<DriverKind>) -> Result<DriverKind, HostError> {
    driver.map_or_else(DriverKind::detect, Ok)
}

fn run(command: &Command) -> Result<(), CliError> {
    let command = match command {
        Command::Serve { driver, .. } => {
            resolve_driver(*driver)?;
            "serve"
        }
        Command::Up { driver } => {
            resolve_driver(*driver)?;
            "up"
        }
        Command::Ls => "ls",
        Command::Open { .. } => "open",
        Command::Pause { .. } => "pause",
        Command::Resume { .. } => "resume",
        Command::Rm { .. } => "rm",
        Command::Image { .. } => "image build",
        Command::Snapshot { .. } => "snapshot build",
    };
    Err(CliError::NotYetImplemented { command })
}

fn main() -> ExitCode {
    match run(&Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("hotseat: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_driver_and_listen_address() {
        let cli = Cli::try_parse_from([
            "hotseat",
            "serve",
            "--listen",
            "0.0.0.0:8080",
            "--driver",
            "gvisor",
        ])
        .expect("parses");
        assert!(matches!(
            cli.command,
            Command::Serve { listen, driver: Some(DriverKind::Gvisor) }
                if listen.port() == 8080
        ));
        assert!(Cli::try_parse_from(["hotseat", "up", "--driver", "docker"]).is_err());
    }

    #[test]
    fn refuses_invalid_seat_ids() {
        assert!(Cli::try_parse_from(["hotseat", "open", "seat_1"]).is_ok());
        assert!(Cli::try_parse_from(["hotseat", "rm", "../seat"]).is_err());
    }

    #[test]
    fn unbuilt_commands_report_not_implemented() {
        let error = run(&Command::Image {
            command: BuildCommand::Build,
        })
        .expect_err("not built yet");
        assert_eq!(
            error.to_string(),
            "`hotseat image build` is not implemented yet"
        );
    }
}
