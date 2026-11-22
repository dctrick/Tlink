<p align="center">
  <img src="branding/tlink.svg" alt="Tlink" width="120" height="120" />
</p>

<h1 align="center">Tlink</h1>

<p align="center">
  <a href="https://tlink67.vercel.app/">Website &amp; Docs</a>
</p>

Tlink is a standalone Discord audio node written in Rust. It speaks the Lavalink v4 protocol, so Lavalink clients such as Shoukaku connect to it without changes. The popular Lavalink plugins (YouTube, LavaSrc, LavaLyrics, SponsorBlock, LavaSearch) are built in, and there is no JVM to run.

## Status

Tlink is early. The REST API, websocket, sessions, resuming, and Tlink extras pass the Shoukaku compatibility test (23 of 23 checks), and live Discord voice playback (gateway v8, UDP, AEAD-AES-256-GCM, DAVE E2EE, and seeking) is verified with discord.js + Shoukaku.

## Features

- Lavalink v4 REST and websocket API, with the same JSON shapes, events, errors and session resuming
- Track strings in the Lavaplayer format, so clients that decode `encoded` locally keep working
- Discord voice gateway v8 with AES-256-GCM or XChaCha20 transport encryption and DAVE end to end encryption
- Audio send threads on a fixed 20 ms clock, kept apart from decoding, so a slow decode never delays a frame
- Opus passthrough: YouTube Opus audio goes out without decoding when no filter is active
- All Lavalink filters: volume, equalizer, karaoke, timescale, tremolo, vibrato, distortion, rotation, channel mix, low pass
- Route planner with the four Lavalink strategies for IPv4 and IPv6 blocks
- Prometheus metrics

### Sources

| Source | Notes |
|---|---|
| YouTube | Videos, `ytsearch:`, `ytmsearch:`, playlists, mixes, live streams. Falls back to yt-dlp when YouTube caps a stream |
| Spotify | Links, `spsearch:`, and `sprec:`, played through a YouTube match by ISRC, then by title |
| Deezer | Links, `dzsearch:`, `dzisrc:`, direct Blowfish playback when `arl` + `masterDecryptionKey` are set, otherwise mirrored to YouTube |
| Apple Music | Links and `amsearch:`, played through a YouTube match |
| JioSaavn | Links and `jssearch:`, played through a YouTube match |
| Yandex Music | Links and `ymsearch:`, played through a YouTube match |
| VK Music | Links and `vksearch:`, played through a YouTube match |
| Tidal | Links and `tdsearch:`, played through a YouTube match |
| Qobuz | Links and `qbsearch:`, played through a YouTube match |
| Flowery TTS | `ftts://` text-to-speech streams |
| Bandcamp | Tracks, albums, `bcsearch:` |
| SoundCloud | Links and `scsearch:` |
| Twitch | Live channels |
| Vimeo | Loads; playback is not working yet |
| HTTP | Direct audio file URLs |
| Local | Files on disk, off by default |

### Built in plugin APIs

- Lyrics: `GET /v4/lyrics?track=` and `GET /v4/sessions/{sessionId}/players/{guildId}/track/lyrics`, served from LRCLIB
- SponsorBlock: `GET`, `PUT` and `DELETE /v4/sessions/{sessionId}/players/{guildId}/sponsorblock/categories`, with `SegmentsLoaded` and `SegmentSkipped` events
- Search: `GET /v4/loadsearch?query=&types=track`

### Additions beyond Lavalink

| Endpoint or field | What it does |
|---|---|
| `nextTrack` and `crossfadeMs` in the player update body | Preloads the next track and crossfades into it |
| `POST /v4/sessions/{sessionId}/players/{guildId}/mixer` | Plays another track on top of the current one, for sound effects or TTS |
| `DELETE /v4/sessions/{sessionId}/players/{guildId}/mixer/{layerId}` | Removes a mixer layer |
| `GET /v4/sessions/{sessionId}/players/{guildId}/export` | Exports a player with its track, position, filters and voice state |
| `POST /v4/sessions/{sessionId}/players/import` | Recreates an exported player, so you can move it to another node |
| `GET /v4/sessions/{sessionId}/players/{guildId}/receive` | Websocket that streams received voice audio when `tlink.voiceReceive` is on |
| `POST /v4/tlink/drain` | Marks the node as draining |
| `GET /health` | Unauthenticated health check (`200` normally, `503` while draining) |

These features are written but not yet tested.

## Requirements

- Rust 1.90 or newer (built and tested on 1.99.1)
- CMake and a C compiler, used to build libopus
- yt-dlp on `PATH`, for YouTube videos that the native clients cannot stream in full

## Build and run

```sh
cargo build --release
cp application.example.yml application.yml
./target/release/tlink --config application.yml
```

Tlink reads the same `application.yml` layout as Lavalink, so an existing Lavalink config works. Keys that Tlink does not use are ignored. `LAVALINK_*`, `SERVER_*`, `PLUGINS_*`, `METRICS_*` and `TLINK_*` environment variables override the file, in the same naming scheme as Lavalink:

```sh
LAVALINK_SERVER_PASSWORD=secret SERVER_PORT=2333 ./target/release/tlink
```

You can also pass the config path in `TLINK_CONFIG`. Without either, Tlink loads `application.yml` from the working directory.

### Config sections Tlink adds

```yaml
plugins:
  youtube:
    clients: ["IOS", "ANDROID", "ANDROID_VR"]
    poToken: ""
    visitorData: ""
    potProvider: "http://127.0.0.1:4416"
    ytdlp:
      enabled: true
      path: "yt-dlp"
      extraArgs: []
  lavasrc:
    sources:
      spotify: true
      deezer: true
      applemusic: false
    spotify:
      clientId: ""
      clientSecret: ""

tlink:
  voiceReceive: false
  sendThreads: 2
  opusBitrate: 128000
  packetLossPercent: 5
```

## Connect a client

Point any Lavalink v4 client at Tlink's host, port and password. With Shoukaku:

```js
import { Shoukaku, Connectors } from 'shoukaku';

const shoukaku = new Shoukaku(new Connectors.DiscordJS(client), [
    { name: 'tlink', url: 'localhost:2333', auth: 'youshallnotpass' },
]);
```

`/version` reports `4.2.2+tlink.<version>`, so clients that require Lavalink 4.2 accept the node.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo run -p tlink-sources --example probe -- "ytsearch:lofi"
```

The probe example loads identifiers against the live services and decodes the audio, which is the quickest way to check a source.


### Layout

| Path | Contents |
|---|---|
| `src/` | The `tlink` binary and config loader |
| `crates/tlink-protocol` | Lavalink v4 types and the track codec |
| `crates/tlink-voice` | Voice gateway, UDP, encryption, DAVE |
| `crates/tlink-audio` | Decoder, resampler, timescale, filters, Opus encoder |
| `crates/tlink-sources` | Sources, HTTP and HLS streams, route planner, lyrics, SponsorBlock |
| `crates/tlink-player` | Render workers, send scheduler, player API |
| `crates/tlink-server` | REST, websocket, sessions, stats, metrics |

## Benchmark

Measured on Windows against Lavalink 4.2.2 (JDK 26.0.1) with identical `application.yml` (`http: true`, `opusEncodingQuality: 10`, `resamplingQuality: LOW`, `bufferDurationMs: 400`, `frameBufferDurationMs: 5000`), loading and buffering a local 120s 48 kHz stereo 128 kbps HTTP MP3 across `N` concurrent players (no voice sockets attached for `N > 1`):

| Metric | Tlink 0.1.0 (`--release`) | Lavalink 4.2.2 (Java 26) |
|---|---:|---:|
| Startup time | 276 ms | 4,295 ms |
| Idle RSS (`N = 0`) | 16.3 MB | 485.1 MB |
| `N = 10` RSS / CPU / deficit | 24.5 MB / 0.0% / 0 | 487.2 MB / 0.0% / 0 |
| `N = 100` RSS / CPU / deficit | 60.1 MB / 0.5% / 0 | 519.8 MB / 0.0% / 0 |
| `N = 500` RSS / CPU / deficit | 214.2 MB / 0.0% / 0 | 619.2 MB / 0.0% / 0 |

## License

[MIT](LICENSE)
