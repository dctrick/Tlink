# Tlink

Standalone Discord audio node in Rust, wire compatible with Lavalink v4 (target: Lavalink 4.2.2).

## Stack

- Language and version: Rust (local toolchain rustc 1.99.1, cargo 1.99.1)
- Framework / platform: tokio, axum (planned)
- Build tool and package manager: Cargo workspace (not scaffolded yet)
- Database / storage: none

## Commands

- Build: `cargo build --release` (once scaffolded)
- Test: `cargo test`, single test `cargo test -p <crate> <name>`
- Lint / format: `cargo clippy --all-targets`, `cargo fmt`

## Layout

- `graft/`: tool cache, not project code

## Decisions

- Written from scratch; Lavalink is only the feature list and protocol spec. No ported Lavalink/Lavaplayer code.
- No plugin system: former Lavalink plugins are built in modules behind Cargo features, toggled in config.
- Windows, Linux, macOS are equal targets. Test client: discord.js + Shoukaku.

- Lavalink v4 REST/WS shapes and Lavaplayer track encoding must match exactly; clients decode `encoded` locally.
- Audio send runs on dedicated threads with an absolute deadline clock, not tokio tasks (Lavalink issue #1222).
