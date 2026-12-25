# QuicStreamer

Ultra-low-latency (<100ms) P2P gaming and screen streaming from **Linux (Wayland + xdg-desktop-portal + PipeWire + VA-API)** to **macOS and Windows** over **Iroh QUIC datagrams**.

## Architecture

- **`qs-proto`** — Shared wire protocol:
  - Ephemeral copy-pasteable session tickets (`qst1_...`, Ed25519 EndpointAddr + random 16-byte session token).
  - Unreliable QUIC datagrams with a 20-byte `MediaHeader` for zero-HoL-blocking video and Opus audio delivery.
  - Reliable bidirectional control stream for `Hello`/`Welcome`, `RequestKeyframe` (PLI), `Ping`/`Pong` RTT measurement, `ReceiverStats`, and dynamic codec/audio config updates.
  - Multi-viewer `CodecNegotiator` (AV1 primary, auto-downgrades to H.264 if any viewer lacks AV1 support).
  - Multi-viewer AIMD `AbrController` and `PliThrottler`.
- **`qs-receiver` (`quicstreamer-rx`)** — 100% pure Rust single binary for macOS, Windows, and Linux:
  - Zero GStreamer, PipeWire, D-Bus, or C media runtime dependencies.
  - Serves an embedded WebCodecs (`VideoDecoder` + `AudioDecoder`) + `AudioWorklet` player UI on `127.0.0.1` and opens your default browser automatically.
  - Auto-reconnects on transient network drops and exposes live stats (`H`) and fullscreen (`F` or double-click).
- **`qs-sender` (`quicstreamer-host`)** — Linux host binary:
  - `xdg-desktop-portal` ScreenCast picker via `zbus` (monitor or window, embedded cursor, persistent `restore_token`).
  - Direct PipeWire audio source picker via `pw-dump` + `pipewiresrc` `target-object`: pick any output sink monitor, running app stream, virtual/hardware audio source, or video-only (`--no-audio`).
  - GStreamer 1.28 hardware encoding (`vaav1enc` primary, `vah264enc` fallback, `opusenc` 20ms with inband FEC) with live bitrate control, instant PLI keyframes, and dynamic AV1 <-> H.264 switching.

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
  --width 1920 --height 1080 --fps 60 \
  --start-bitrate 6000 --min-bitrate 1500 --max-bitrate 14000 \
  --audio-target "Easy Effects Sink"
```

You can also pass `--audio-default-sink` to capture the default output sink monitor without prompting, or `--no-audio` for video only.

To force the monitor/window picker again (ignoring saved `restore_token`):

```bash
quicstreamer-host --repick
```

Config defaults live at `~/.config/quicstreamer/config.toml` (pass `--save-config` to persist CLI overrides).

### Receiver (macOS / Windows / Linux)

```bash
quicstreamer-rx
# or jump straight in with a ticket:
quicstreamer-rx "qst1_..."
```

Your default browser opens to a local WebCodecs player on `http://127.0.0.1:<port>/`. Multiple viewers can paste the same ticket simultaneously.

## Testing

```bash
# Pure-Rust protocol and receiver tests
cargo test -p qs-proto -p qs-receiver

# Verify qs-receiver has zero Linux/GStreamer/PipeWire/D-Bus deps
cargo tree -p qs-receiver

# Full Linux build & tests (including VA-API AV1/H.264 + Opus + Iroh loopback tests)
cargo test --workspace
```

## License

MIT
