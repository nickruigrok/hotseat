# Hotseat

The desktop runtime for AI agents. Each agent gets a **Seat**: an isolated Linux desktop, started from a snapshot in milliseconds, that a person can take over and hand back.

## Layout

| Path | What it is |
| :-- | :-- |
| `crates/hotseat-proto` | Wire types shared by host, guest and clients: Seat API JSON, binary stream frames |
| `crates/hotseat-guest` | `hotseat-guest`, PID 1 inside each Seat: compositor, shell, encoder, arbiter |
| `crates/hotseat-host` | Host library: the `SeatDriver` trait and drivers, Seat lifecycle, egress, API |
| `crates/hotseat-mcp` | MCP tools over the Seat API |
| `crates/hotseat-cli` | `hotseat`, the only binary users install |
| `packages/sdk` | `@hotseat/sdk`, the TypeScript client (Apache-2.0) |
| `packages/viewer` | `@hotseat/viewer`, zero-dependency stream decoder and viewer (Apache-2.0) |
| `packages/react` | `@hotseat/react`, headless React bindings (Apache-2.0) |

Commands are in [CONTRIBUTING.md](CONTRIBUTING.md). Every change passes `cargo fmt`, `cargo clippy -D warnings`, `cargo test`, `cargo deny check`, `vp check`, `vp test` and `vp run -r build`.

## Naming

- The core noun is **Seat**, everywhere: CLI, REST paths, SDK, MCP tools (`seat_*`).
- Modes are `agent`, `human` and `observe` (`SeatMode`).
- The host binary is `hotseat`; the guest binary is `hotseat-guest`.
- JSON fields are `camelCase`, enum values `snake_case`.

## Architecture rules

- **One protocol.** `hotseat-proto` defines every type that crosses a boundary. `@hotseat/viewer` and `@hotseat/sdk` mirror it, and the stream frames are tested byte for byte against `crates/hotseat-proto/testdata/frames.json` on both sides. Change the wire format in both, and the vectors, in one pull request.
- **One seam per platform.** Everything above `SeatDriver` is shared. A driver only boots, restores, pauses and destroys a Seat.
- **Takeover lives in one place:** the guest's arbiter. Nothing else decides who drives.
- **Isolation is never optional.** Seats run in a microVM or gVisor, never as a host process. Egress rules live on the host. Snapshots restore only with VMGenID.
- **The guest uses `epoll`, never `io_uring`** (gVisor blocks it), and runs three threads: compositor, encoder, and a `current_thread` Tokio runtime for I/O.
- **Client packages are unstyled.** The viewer draws on a canvas and has no dependencies; the React package is headless. Host apps bring their own design.

## Code standards

- **Simplest design that is secure.** No features, settings or code paths nobody asked for. Validate input at the boundary, then trust the types.
- **Rust** inherits the workspace lints: `clippy::all` and `clippy::pedantic` are errors, and so are `unwrap`, `expect`, `panic!`, `todo!`, `unimplemented!`, `dbg!`, printing and `unsafe`. Tests may `unwrap` and `expect` (`clippy.toml`). Only `hotseat-cli` prints. `unsafe` is allowed only per module for FFI or syscalls, each block with a `// SAFETY:` comment. Decoders never panic and bound every allocation.
- **TypeScript** is checked by Ultracite through Vite+ (`vp check`): type-aware lint, `strict`, `noUncheckedIndexedAccess` and `exactOptionalPropertyTypes`. A type assertion needs a `// SAFETY:` comment. Object keys are sorted by the formatter, so never read a stream inside an object literal: read fields into locals in wire order first.
- **Tests** go through public interfaces and mock only outside systems at their boundary (`fetch`, `WebSocket`). No tests that restate the implementation.
- **Never skip hooks or loosen a lint rule** to make code pass.

## Git

- Conventional Commits: `<type>(<scope>): <summary>`; scopes `proto`, `guest`, `host`, `mcp`, `cli`, `sdk`, `viewer`, `react`, `image`, `deps`, `repo`.
- Branches: `<type>/<kebab-description>`.
- No AI attribution in commits or pull requests.
