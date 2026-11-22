# Tlink

Standalone Discord audio node in Rust, wire compatible with Lavalink v4 (target: Lavalink 4.2.2).

## Stack

- Rust 2024 edition, Cargo workspace (local toolchain rustc 1.99.1)
- tokio, axum 0.8, reqwest 0.13, symphonia 0.6, opus 0.4 (libopus built with cmake), davey 0.2 (DAVE)
- No database

## Commands

- Build: `cargo build --release`
- Test: `cargo test --workspace` (plain `cargo test` only tests the root binary), single test `cargo test -p <crate> <name>`
- Lint: `cargo clippy --workspace --all-targets` (do not run `cargo fmt`, it breaks the aligned `=` style)
- Run: `cargo run --release -- --config application.yml` (copy `application.example.yml` first; `application.yml` is gitignored)
- Live source probe: `cargo run -p tlink-sources --example probe -- <identifier>...`

## Layout

- `src/`: the tlink binary (root package), `application.yml` loader with `LAVALINK_*` env overrides
- `crates/tlink-protocol`: Lavalink v4 JSON types, Lavaplayer track codec
- `crates/tlink-voice`: voice gateway v8, UDP, AEAD, DAVE, receive
- `crates/tlink-audio`: decoder, resampler, timescale, filters, Opus encoder
- `crates/tlink-sources`: source managers, HTTP/HLS streams, route planner, lyrics, SponsorBlock
- `crates/tlink-player`: render workers, send scheduler, player API
- `crates/tlink-server`: REST, WebSocket, sessions, stats, metrics
- `graft/`: tool cache, not project code

## Traps

- YouTube: unauthenticated clients (IOS, ANDROID, ANDROID_VR) get 403 after about 768 KB for most videos (Nov 2026). The open path probes the stream tail, then falls back to yt-dlp (`plugins.youtube.ytdlp`, same approach as the Xerona bot) and buffers its stdout in memory so seeking works. After one cap, native clients are skipped for 10 minutes. yt-dlp must be on PATH.
- YouTube: player requests need `visitorData`, otherwise LOGIN_REQUIRED bot checks.
- YouTube: Range requests over 1 MiB return 403; `STREAM_WINDOW` stays at 1 MiB.
- A stale `tlink.exe` keeps port 2333 after a session ends; stop it before restarting.
- SoundCloud stream lookup returns 404 (unverified fix: `track_authorization`); search and resolve work.

## Decisions

- Written from scratch; Lavalink is only the feature list and protocol spec. No ported Lavalink/Lavaplayer code.
- No plugin system: former Lavalink plugins are built in and toggled in config.
- Windows, Linux, macOS are equal targets. Test client: discord.js + Shoukaku.
- Lavalink v4 REST/WS shapes and Lavaplayer track encoding must match exactly; clients decode `encoded` locally.
- Audio send runs on dedicated threads with an absolute deadline clock, not tokio tasks (Lavalink issue #1222).
- Own resampler instead of rubato: timescale and vibrato need smooth variable ratios.
- `/version` reports `4.2.2+tlink.<version>` so clients that gate on Lavalink 4.2 accept the node.
