# Hotseat

**Isolated microVM desktops for AI agents, with instant human takeover.**

[![CI](https://github.com/nickruigrok/hotseat/actions/workflows/ci.yml/badge.svg)](https://github.com/nickruigrok/hotseat/actions/workflows/ci.yml) [![Core: AGPL-3.0-only](https://img.shields.io/badge/core-AGPL--3.0--only-blue)](LICENSE) [![SDKs: Apache-2.0](https://img.shields.io/badge/SDKs-Apache--2.0-blue)](packages/sdk/LICENSE) [![Rust 2024](https://img.shields.io/badge/rust-2024_edition-orange?logo=rust)](Cargo.toml)

Hotseat is a standalone desktop runtime that gives every AI agent its own isolated Linux computer—a **Seat**. Each Seat boots in a microVM (Firecracker on Linux KVM, libkrun on macOS, or gVisor where KVM isn't available), renders a lightweight Wayland desktop in a single Rust binary, and streams live to any browser over one WebSocket. When an agent hits MFA, a CAPTCHA, or a judgment call, a person clicks in to take over and hands control straight back without breaking session state.

> [!NOTE]
> Hotseat is in early development and not ready for production use yet. Outside code contributions are not accepted at this stage.

## Why Hotseat

- **Fast startup.** Firecracker copy-on-write memory snapshots restore warm desktops with shared read-only pages across concurrent Seats.
- **Strong isolation.** Every Seat runs in a microVM (Firecracker or libkrun) or a gVisor sandbox, never as a bare host process. Outbound egress is default-deny and enforced on the host.
- **Atomic human handoff.** One arbiter enforces who drives (`agent`, `human`, or `observe`). Agent actions are rejected while a person is in control so inputs never collide.
- **Efficient streaming.** Static screens send zero frames. UI updates stream as crisp WebP tiles, motion switches to H.264, and one-way audio streams as Opus—over a single WebSocket on port 443.
- **Single binary, no container daemon.** `hotseat` runs Seats on Linux and macOS without Docker or a separate daemon.
- **Embeddable.** Ships with a zero-dependency browser viewer, headless React bindings, a typed TypeScript SDK, and an MCP server.

## How it works

```mermaid
flowchart TB
  subgraph Client["Your app"]
    Viewer["@hotseat/viewer · @hotseat/react"]
    Agent["Agent: @hotseat/sdk or MCP"]
  end

  subgraph Host["hotseat (host)"]
    API["HTTP · WebSocket · MCP API"]
    Pool["Seat manager & snapshot pool"]
    Net["Egress firewall & MP4 replay"]
    Driver["SeatDriver: Firecracker | libkrun | gVisor"]
  end

  subgraph Seat["Seat (isolated guest)"]
    Guest["hotseat-guest (PID 1)<br/>Wayland compositor · desktop shell · takeover arbiter"]
    Encoder["Encoder: WebP tiles · H.264 · Opus"]
    Apps["Chromium · any Linux app"]
  end

  Viewer <-->|"WS /v1/seats/:id/stream"| API
  Agent <-->|"HTTP · MCP · CDP"| API
  API <--> Pool
  Pool --> Driver
  API <--> Net
  Net <-->|"vsock or unix socket"| Guest
  Apps <-->|"Wayland"| Guest
  Guest --> Encoder
  Encoder --> Net
```

The host (`hotseat`) runs on your server or laptop. Inside each Seat, `hotseat-guest` runs as PID 1—one static Rust binary combining the Wayland compositor, desktop shell, stream encoder, and control channel. A minimal `SeatDriver` trait is the only layer that varies between Firecracker, libkrun, and gVisor.

## Quickstart

On a Mac with Apple silicon, or on Linux (in WSL 2 on Windows):

```sh
curl -fsSL https://raw.githubusercontent.com/nickruigrok/hotseat/main/install.sh | sh
hotseat doctor       # Check this machine can run Seats
hotseat up           # Boot a Seat and open it in your browser
```

A Seat has no network unless you give it one: `hotseat up --egress allow` opens it to any public host, and `--egress github.com,*.openai.com` to just those. Private networks, loopback and cloud metadata stay blocked either way.

The installer puts `hotseat` in `~/.local/bin`, checked against the release's SHA-256; on macOS it bundles libkrun, so there is nothing else to install. The first `hotseat up` downloads the Seat image for your machine and verifies it the same way. On Linux, Seats run in Firecracker when `/dev/kvm` is available and in gVisor otherwise; `hotseat doctor` names what is missing.

`hotseat update` replaces `hotseat`, and on macOS its libkrun, with the latest release, checked the same way; `--check` only says whether one is out, and `--version v0.1.0` installs that release instead. At a terminal, `hotseat` looks for a newer release at most once a day and mentions it on standard error; `HOTSEAT_NO_UPDATE_CHECK=1` turns that off.

### Build from source

Prerequisites: Rust (stable), Node.js 24, and pnpm 12.

```sh
git clone https://github.com/nickruigrok/hotseat.git
cd hotseat
cargo test --workspace              # Rust workspace
pnpm install && pnpm exec vp test   # TypeScript packages
cargo run -p hotseat-cli -- --help  # `hotseat` CLI
```

## Drive a Seat: `@hotseat/sdk`

```ts
import { HotseatClient } from "@hotseat/sdk";

const hotseat = new HotseatClient({
  baseUrl: "http://127.0.0.1:7420",
  apiKey: process.env.HOTSEAT_API_KEY,
});

// Create an isolated desktop (machine, network, and optional light/dark theme)
const seat = await hotseat.seats.create({
  viewport: { width: 1440, height: 900 },
  theme: {
    mode: "light", // or shorthand: theme: "light" | "dark"
    chrome: "windowed", // or "borderless" for a full-bleed single-app embed
    accent: "#635BFF",
    radius: 8,
    light: { wallpaper: "mist", surface: "#FFFFFF" }, // "mist" | "mesh" | "dunes" | "arcs"
    dark: { wallpaper: "dunes", surface: "#131929", accent: "#818CF8" }, // or a WebP data URL
  },
  egress: { policy: "allowlist", hosts: ["app.example.com"] },
  profile: "billing", // optional persistent /home/seat and installed packages
  audio: true,
});

// Launch apps, inspect the accessibility tree, and drive by element ref or pixels
await seat.launch({ url: "https://app.example.com" });
const tree = await seat.a11yTree();
await seat.click({ ref: "e14" }); // target an element from a11yTree()
await seat.click({ x: 420, y: 180 }); // or click exact screen coordinates
await seat.type("INV-2026-0042");
await seat.key("Enter");
const png = await seat.screenshot();

// Flip light/dark mode live — keeps configured light/dark palettes & chrome
await seat.update({ theme: "dark" });

// Hand off to a human and mint a short-lived, Seat-scoped viewer token
await seat.requestHuman("Complete MFA verification");
const { streamUrl, token } = await seat.createViewerToken({
  mode: "human",
  ttlSeconds: 300,
});

await seat.pause(); // hibernate to disk, freeing host RAM
await seat.resume();
await seat.destroy();
```

An agent action submitted while a person is driving fails with `HotseatError` (`seat_in_human_mode`).

## Watch and take over: `@hotseat/react`

`<HotseatView />` renders an unstyled `<canvas>`; style your own controls in your own design system.

```tsx
import { HotseatView, useHotseat, type HotseatHandle } from "@hotseat/react";
import { useRef } from "react";

export function AgentDesktop({
  streamUrl,
  token,
}: {
  streamUrl: string;
  token: string;
}) {
  const ref = useRef<HotseatHandle>(null);
  const { connected, mode, muted, setMuted, takeOver, handBack } =
    useHotseat(ref);

  return (
    <section>
      <p>{connected ? `Driven by: ${mode}` : "Connecting…"}</p>
      <button onClick={() => setMuted(!muted)}>
        {muted ? "Unmute" : "Mute"}
      </button>
      {mode === "human" ? (
        <button onClick={() => handBack({ note: "MFA completed" })}>
          Hand back
        </button>
      ) : (
        <button onClick={() => takeOver()}>Take over</button>
      )}
      <HotseatView
        ref={ref}
        url={streamUrl}
        token={token}
        className="desktop"
      />
    </section>
  );
}
```

No framework? `@hotseat/viewer` has no dependencies and ships a custom element:

```html
<script type="module">
  import { defineHotseatViewer } from "@hotseat/viewer/element";
  defineHotseatViewer();
</script>
<hotseat-viewer url="wss://…/v1/seats/seat_1/stream" token="…"></hotseat-viewer>
```

## Repository layout

| Path | What it is | License |
| :-- | :-- | :-- |
| `crates/hotseat-proto` | Wire types: Seat API JSON and the binary stream frames | AGPL-3.0-only |
| `crates/hotseat-guest` | PID 1 inside every Seat: compositor, shell, encoder, takeover arbiter | AGPL-3.0-only |
| `crates/hotseat-host` | The host library: `SeatDriver`, Seat lifecycle, egress, replay, API | AGPL-3.0-only |
| `crates/hotseat-mcp` | The MCP tools over the Seat API | AGPL-3.0-only |
| `crates/hotseat-cli` | `hotseat`, the one binary people install | AGPL-3.0-only |
| `packages/sdk` | `@hotseat/sdk`: typed client for the Seat API | Apache-2.0 |
| `packages/viewer` | `@hotseat/viewer`: zero-dependency stream decoder, viewer and custom element | Apache-2.0 |
| `packages/react` | `@hotseat/react`: headless `<HotseatView />` and `useHotseat` | Apache-2.0 |

The stream's wire format lives in `crates/hotseat-proto/src/frame.rs`; `@hotseat/viewer` is tested byte for byte against the same vectors (`crates/hotseat-proto/testdata/frames.json`).

## Licensing

Hotseat is dual-licensed by component:

- **Core runtime** (`crates/` and everything not listed below): [GNU Affero General Public License v3.0 only](LICENSE). If you modify Hotseat and offer it to others over a network, you share your changes under the same license.
- **Client packages** (`packages/sdk`, `packages/viewer`, `packages/react`): [Apache License 2.0](packages/sdk/LICENSE). Embed them in any application, open or closed source. Talking to a Hotseat host over its API does not make your application a derivative of the core.

## Contributing and security

Hotseat is not accepting outside code contributions yet while the core architecture is being built out; see [CONTRIBUTING.md](CONTRIBUTING.md) and the [Code of Conduct](CODE_OF_CONDUCT.md) for details. To report a vulnerability, follow [SECURITY.md](SECURITY.md); never open a public issue for one.
