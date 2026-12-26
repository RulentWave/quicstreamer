# QuicStreamer

QuicStreamer streams your Linux Wayland screen and audio directly to macOS, Windows, and Linux web browsers over Iroh QUIC reliable unidirectional streams.

## How It Works

You configure stream settings **before** streaming starts. Settings stay locked while the stream is live so encoder pipelines stay simple and predictable. When you stop a stream, connected viewers return to **Standby** on the **same session ticket**. You can change codecs, bitrate, resolution, or audio source and start again without sending a new link.

- **`qs-proto`** — Shared wire protocol:
  - Copy-paste session tickets (`qst1_...`) with constant-time token verification.
  - Separate reliable QUIC unidirectional streams for video and audio, using a 24-byte `MediaFrameHeader` and monotonic `SessionEpoch`.
  - Bidirectional control stream for `Hello`/`Welcome`, `StreamStarted`, `VideoConfigReady`, `StreamStandby`, `AudioMuteChanged`, `RequestKeyframe`, `Ping`/`Pong`, and stats.
- **`qs-receiver` (`quicstreamer-rx`)** — Pure Rust single binary for macOS, Windows, and Linux:
  - No GStreamer, PipeWire, D-Bus, or ratatui dependencies.
  - Serves an embedded WebCodecs + `AudioWorklet` player on `127.0.0.1` with strict loopback `Host`/`Origin` checks.
  - Shows a Standby overlay when the host stops streaming and automatically resumes when the host starts again on the same ticket.
- **`qs-sender` (`quicstreamer-host`)** — Linux Wayland host:
  - Interactive Ratatui interface with three clear phases: **Setup (Standby)**, **Starting**, and **Live**.
  - Linear zero-copy GStreamer video pipeline (PipeWire / `vapostproc` / VA-API, with fallback for Vulkan and CPU encoders) and optional Opus audio capture via PipeWire.
  - Soft audio mute (`m`) drops audio frames while live without restarting PipeWire.

## Quickstart

### Host (Linux Wayland)

```bash
cargo run --release -p qs-sender
```

1. Copy the persistent `qst1_...` ticket shown in the header (`c`).
2. Adjust codec, encoder, rate control, fixed bitrate, resolution cap, FPS, and audio source in **Setup**.
3. Press `s` (or select **Start Streaming** and press `Enter`) to pick a screen/window and go live.
4. While live: `m` toggles soft mute, `f` forces a keyframe, `x` or `Esc` stops back to **Standby** on the same ticket, `q` quits.

Common CLI flags:

```bash
quicstreamer-host \
  --codec av1 \
  --encoder vaav1enc \
  --rate-control cbr \
  --bitrate 8000 \
  --width 1920 --height 1080 --fps 60 \
  --audio-bitrate 128
```

Use `--no-tui` / `--headless` to auto-start without the terminal UI, `--auto-start` to start immediately inside the TUI, `--restore` to reuse the saved portal token, `--no-audio` for video only, and `--log-file <PATH>` to append plain-text `debug` logs to a file (uses `RUST_LOG` if set; keeps the terminal/TUI at `info`). Config defaults live at `~/.config/quicstreamer/config.toml`.

### Receiver (macOS / Windows / Linux)

```bash
quicstreamer-rx
# or open directly with a ticket:
quicstreamer-rx "qst1_..."
```

Your browser opens to `http://127.0.0.1:<port>/`. Press `H` for stats and `F` (or double-click) for fullscreen. Pass `--log-file <PATH>` to append plain-text `debug` logs to a file (uses `RUST_LOG` if set; keeps the terminal at `info`).

## Testing

```bash
just qa-fast     # fmt, strict clippy, check, unit + UI tests, dep purity
just qa-net      # reliable stream framing, Standby <-> Live loopback, slow-viewer isolation
just qa-tui      # golden TestBackend layout checks + real PTY interactive test
just qa-gpu      # serialized hardware encoder matrix, hardware_, and opusenc_ tests
just qa-e2e      # Playwright Chromium WebCodecs E2E
just qa-kani     # formal verification of qs-proto framing & epoch math
just qa-deny     # advisories, bans, licenses, and sources check
just qa-mutants  # mutation testing on qs-proto core modules
```

## License

MIT
