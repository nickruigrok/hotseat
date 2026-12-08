# Contributing to Hotseat

> [!NOTE]
> Hotseat is in early development and **is not accepting outside pull requests yet** while the core architecture is being built out. Bug reports, ideas and security reports are still welcome.

This guide documents the local setup, checks and conventions used in this repository.

## Prerequisites

- **Rust**, stable, through [rustup](https://rustup.rs). `rust-toolchain.toml` adds `rustfmt` and `clippy`.
- **cargo-deny**: `cargo install --locked cargo-deny`.
- **Node.js 24** (`.node-version`) and **pnpm 12**: `corepack enable` picks the version in `package.json`.
- **lefthook** runs the git hooks. It is a dev dependency: `pnpm install` installs it and the hooks.

## Commands

| Command | What it does |
| :-- | :-- |
| `pnpm install` | Install the TypeScript dependencies and the git hooks |
| `cargo fmt --all` | Format the Rust code |
| `cargo clippy --workspace --all-targets -- -D warnings` | Lint the Rust code |
| `cargo test --workspace` | Test the Rust code |
| `cargo deny check` | Check Rust dependencies: advisories, licenses, duplicates, sources |
| `pnpm exec vp check` | Format, lint and type-check the TypeScript (`vp check --fix` fixes) |
| `pnpm exec vp test` | Test the TypeScript packages |
| `pnpm exec vp run -r build` | Build every package to ESM and `.d.ts` with `vp pack` |
| `pnpm exec secretlint "**/*"` | Scan for committed secrets |

CI runs all of them on every pull request. The hooks run the fast ones before you commit and push.

## Conventions

- **Commits and pull request titles** follow [Conventional Commits](https://www.conventionalcommits.org): `<type>(<scope>): <summary>`, such as `feat(proto): add the clipboard frame`. The scope is the crate or package: `proto`, `guest`, `host`, `mcp`, `cli`, `sdk`, `viewer`, `react`, `image`, `deps` or `repo`. Keep the summary short and factual, without ticket numbers.
- **Branches** are `<type>/<kebab-description>` with the same types: `feat/wayland-compositor`, `fix/audio-jitter-buffer`.
- **Pull requests** are squash-merged, so the title is the commit on `main`.
- **No AI attribution.** Commits and pull requests name only the people who wrote them: no AI co-author trailers, "Generated with" footers or agent session links. The `commit-msg` hook and CI refuse them. You are the author of what you submit, whatever tools you used.
- **Never skip the hooks** (`--no-verify`), and never loosen a lint rule to make code pass: fix the code.
- **Dependencies** are pinned exactly: Rust versions in `Cargo.toml`'s `[workspace.dependencies]`, npm versions in the `catalog` in `pnpm-workspace.yaml`. New npm versions wait 3 days before pnpm installs them.

See [AGENTS.md](AGENTS.md) for the architecture rules and code standards.

## Licensing of contributions

Contributions are licensed under the license of the code they change: AGPL-3.0-only for the core, Apache-2.0 for `packages/*`.

Sign off every commit to certify the [Developer Certificate of Origin](https://developercertificate.org): that you wrote the change or have the right to submit it under the project's licenses.

```sh
git commit -s -m "fix(viewer): skip frames from a newer host"
```

This adds a `Signed-off-by: Your Name <you@example.com>` line with your git identity.

## Reporting bugs and vulnerabilities

Open a [bug report](https://github.com/nickruigrok/hotseat/issues/new/choose) for bugs. Report vulnerabilities privately as [SECURITY.md](SECURITY.md) describes.
