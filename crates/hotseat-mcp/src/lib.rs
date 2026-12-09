//! The MCP server Hotseat serves over the Seat API: `seat_*` tools that
//! each run one action on a Seat, spoken as JSON-RPC 2.0 over a stream
//! such as standard input and output. Input tools are refused while a
//! person drives.

pub mod client;
pub mod server;
pub mod tools;

pub use client::{ClientError, DEFAULT_HOST, HostClient};
pub use server::{MAX_IN_FLIGHT_CALLS, MAX_LINE_LEN, Server, serve};
pub use tools::{TOOLS, Tool};
