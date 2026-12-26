# QuicStreamer

Ultra-low-latency (<100ms) P2P gaming and screen streaming from **Linux (Wayland + xdg-desktop-portal + PipeWire + VA-API)** to **macOS and Windows** over **Iroh QUIC datagrams**.

## Architecture

- **`qs-proto`** — Shared wire protocol:
  - Ephemeral copy-pasteable session tickets (`qst1_...`, Ed25519 EndpointAddr + random 16-byte session token).
  - Unreliable QUIC datagrams with a 20-byte `MediaHeader` for zero-HoL-blocking video and Opus audio delivery.
  - Reliable bidirectional control stream for `Hello`/`Welcome`, `RequestKeyframe` (PLI), `Ping`/`Pong` RTT measurement, `ReceiverStats`, and dynamic codec/audio config updates.
  - Multi-viewer `CodecNegotiator` (`AV1 > H.265 > H.264 > VP9`), auto-downgrading when an incompatible viewer joins and auto-upgrading back to preferred when they leave.
  - Multi-viewer AIMD `AbrController` (with `ABR` and `Fixed` manual bitrate modes) and `PliThrottler`.
- **`qs-receiver` (`quicstreamer-rx`)** — 100% pure Rust single binary for macOS, Windows, and Linux:
  - Zero GStreamer, PipeWire, D-Bus, or C media runtime dependencies.
  - Serves an embedded WebCodecs (`VideoDecoder` + `AudioDecoder` for AV1, H.265/HEVC, H.264, VP9, and Opus) + `AudioWorklet` player UI on `127.0.0.1` and opens your default browser automatically.
  - Auto-reconnects on transient network drops and exposes live stats (`H`) and fullscreen (`F` or double-click).
- **`qs-sender` (`quicstreamer-host`)** — Linux host binary:
  - Interactive **Ratatui** terminal dashboard (startup audio picker, portal wait state, live controls, 60s video bitrate sparkline, viewers table, and collapsible/scrollable logs) with keyboard & mouse support. Falls back automatically to plain CLI logs when not attached to a TTY or when `--no-tui` / `--headless` is passed.
  - `xdg-desktop-portal` ScreenCast picker via `zbus` (monitor or window, embedded cursor, prompts on startup by default, optional `--restore` to reuse the saved `restore_token`, live repick via `r` without dropping viewers).
  - Direct PipeWire audio source picker via `pw-dump` + `pipewiresrc` `target-object`: pick/mix any output sink monitor, running app stream, virtual/hardware audio source, mute (`m`), or video-only (`--no-audio`).
  - Auto-discovered GStreamer encoders per codec (VA-API primary/secondary GPUs, Vulkan, NVENC, SVT-AV1, x264, x265, VP9) with live rate-control (`CBR`/`VBR`/`CQP`/`QVBR`), speed/quality preset, QP, ABR/Fixed bitrate, resolution/FPS cap, and Opus audio bitrate controls.

## Quickstart

### Host (Linux Wayland)

```bash
cargo run --release -p qs-sender
```

1. Pick a PipeWire audio source in the interactive prompt (output sink monitor, running app, audio source, or video-only).
2. Choose your monitor or window in the KDE ScreenCast portal dialog.
3. Copy the printed `qst1_...` session ticket (also copied via `wl-copy` if installed) and send it to your viewer(s).

Common flags:

```bash
quicstreamer-host \
  --codec av1 \
  --encoder vaav1enc \
  --rate-control cbr \
  --width 1920 --height 1080 --fps 60 \
  --bitrate-mode abr --start-bitrate 6000 --min-bitrate 1500 --max-bitrate 14000 \
  --audio-bitrate 128 \
  --audio-target "Easy Effects Sink"
```

You can also pass `--bitrate 12000` (implies fixed mode), `--qp 26`, `--speed 6`, `--audio-default-sink`, `--no-audio`, or `--no-tui` / `--headless` for plain CLI logging.

Inside the Ratatui dashboard:
- `Tab` switches pane · `↑/↓` (`j/k`) moves · `←/→` or `-/+` (hold `Shift` for coarse steps) adjusts · `Enter` types exact values
- `f` force keyframe · `c` copy ticket · `s` save settings to `~/.config/quicstreamer/config.toml` · `a` switch audio · `m` mute/unmute · `r` repick screen · `l` collapse/expand logs · `?` help · `q` quit
- Codecs without a host encoder or unsupported by any connected viewer are grayed out and blocked from selection.

By default, `quicstreamer-host` opens the monitor/window picker on every launch (`--repick` is accepted for compatibility). To reuse the saved `restore_token` and skip the picker prompt:

```bash
quicstreamer-host --restore
```

Config defaults live at `~/.config/quicstreamer/config.toml` (pass `--save-config` to persist CLI overrides).

### Receiver (macOS / Windows / Linux)

```bash
quicstreamer-rx
# or jump straight in with a ticket:
quicstreamer-rx "qst1_..."
```

Your default browser opens to a local WebCodecs player on `http://127.0.0.1:<port>/`. Multiple viewers can paste the same ticket simultaneously.

## Testing & Automated QA

Use the unified `Justfile` to run each QA tier locally (or run all tiers and generate a Markdown report under `target/qa-reports/latest.md`):

```bash
# Fast CI-matching checks (fmt, clippy, check, unit/loopback/UI tests, receiver dep purity)
just qa-fast

# Simulated network impairment (loss/reordering/duplication/bursts), ABR recovery, and Iroh loopback
just qa-net

# Golden TestBackend TUI layout checks + real PTY interactive host tests
just qa-tui

# Auto-discovered local GPU / encoder capability matrix (VA-API dGPU/iGPU, Vulkan, CPU)
just qa-gpu

# One-time Playwright Chromium install (isolated under qa/browser/) + full-stack browser E2E
just qa-browser-setup
just qa-e2e

# Run all tiers sequentially and write target/qa-reports/qa-<timestamp>.md (plus latest.md)
just qa-all
```

For headless E2E or manual testing without triggering the Wayland ScreenCast portal or PipeWire, both binaries support local QA flags:

```bash
quicstreamer-host --synthetic --no-relays --ticket-file /tmp/qs.ticket --width 640 --height 360 --fps 30
quicstreamer-rx "$(cat /tmp/qs.ticket)" --no-relays --no-open --port 0
```

## License

MIT
