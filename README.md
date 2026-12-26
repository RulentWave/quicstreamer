# QuicStreamer

QuicStreamer streams a Linux Wayland screen and audio directly to web browsers on macOS, Windows, and Linux with low latency.

It connects host and viewers peer-to-peer over encrypted [Iroh](https://iroh.computer/) QUIC streams, falling back to an Iroh relay automatically when firewalls block a direct connection. Multiple people can watch at once, and a slow connection for one viewer will not stall other viewers or cut out audio.

## How a session works

QuicStreamer uses one session ticket (`qst1_...`) for your whole session so you never have to send a new link when you change settings:

1. **Standby (Setup)** — When you open the host app, it creates a `qst1_...` ticket right away. You can share this ticket before you even start streaming. Anyone who connects early sees a waiting screen. While in Standby, you choose your video format, encoder, bitrate, resolution limit, frame rate, and audio sources.
2. **Live** — When you start streaming, your desktop asks which screen or window to share. Once live, stream settings stay locked so encoding stays smooth and predictable. You can mute or unmute audio at any time without restarting audio capture.
3. **Stop and adjust** — When you stop the stream, viewers stay connected and return to the waiting screen on the **same ticket**. You can switch codecs, pick different audio apps, or change bitrates and start streaming again immediately.

---

## Watch a stream (macOS, Windows, Linux)

Viewers only need the `quicstreamer-rx` binary and a modern browser (Chrome, Edge, Safari, or Firefox). It is a single file with no extra media libraries to install.

### 1. Start the receiver

Download `quicstreamer-rx` from the latest release (or build it with `cargo build --release -p qs-receiver`) and run it:

```bash
quicstreamer-rx
```

Or pass the host's ticket directly to connect right away:

```bash
quicstreamer-rx "qst1_..."
```

### 2. Watch in your browser

`quicstreamer-rx` starts a local web player on `127.0.0.1` and opens your default browser automatically. Only your own computer can access this local page.

1. Paste the host's `qst1_...` ticket if you did not pass it on the command line.
2. Optionally type a display name so the host can see who connected.
3. Click **Connect**. If your browser blocks autoplay sound, click **Click to enable audio** on the video stage.

### Viewer shortcuts and options

- **Player keys:** Press `H` to show or hide live stats (format, resolution, FPS, ping, bitrate, and direct vs. relay connection). Press `F` or double-click the video for fullscreen.
- **Useful flags:**
  - `--name <NAME>` — Pre-fill your display name (up to 64 characters).
  - `--port <PORT>` — Pick a specific localhost port instead of an automatic free port.
  - `--no-open` — Do not open the browser window automatically.
  - `--log-file <PATH>` — Append detailed debug logs to a file.

---

## Host a stream (Linux Wayland)

### What you need on the host

- **Linux with Wayland** and `xdg-desktop-portal` screen sharing (such as KDE Plasma, GNOME, Sway, or Hyprland).
- **PipeWire** (including `pw-dump` for listing apps and audio devices).
- **GStreamer 1.0** plugins for PipeWire, Opus audio, and at least one video encoder:
  - Hardware encoders: VA-API (AMD/Intel), NVENC (NVIDIA), or Vulkan Video.
  - CPU encoders: SVT-AV1, x264, x265, or VP9.
- **`wl-copy`** (`wl-clipboard`, optional) so pressing `c` copies the ticket straight to your clipboard.

### Start the interactive host

Download `quicstreamer-host` from the latest release (or run `cargo run --release -p qs-sender`):

```bash
quicstreamer-host
```

1. Press `c` to copy the `qst1_...` session ticket shown at the top, then send it to your viewers.
2. Use `↑`/`↓` to pick a setting and `←`/`→` or `Enter` to change it:
   - **Video:** Choose **AV1**, **H.265**, **H.264**, or **VP9**, pick a discovered hardware or CPU encoder, and set rate control (`CBR`, `VBR`, `CQP`, or `QVBR`), bitrate, resolution cap, and FPS.
   - **Audio:** Open **Audio Source** (`Enter`) to capture all system audio, video only, or press `Space` to select and mix one or more individual apps and microphones.
3. Optional: Press `w` to save your current choices as defaults in `~/.config/quicstreamer/config.toml`.
4. Press `s` (or select **Start Streaming** and press `Enter`), then choose a monitor or window in your desktop's screen-sharing dialog.

### Host keyboard shortcuts

| When | Key | Action |
| :--- | :--- | :--- |
| **Setup (Standby)** | `↑` / `↓` | Move between settings |
| | `←` / `→` | Cycle options or adjust values |
| | `Enter` | Type an exact number, open the audio picker, or start streaming |
| | `s` | Start streaming |
| | `w` | Save current settings to `config.toml` |
| **Starting** | `Esc` | Cancel waiting for the desktop screen-picker dialog |
| **Live** | `m` | Mute or unmute outgoing audio immediately |
| | `f` | Send a fresh video keyframe |
| | `x` or `Esc` | Stop streaming and return viewers to Standby on the same ticket |
| **Anywhere** | `c` | Copy the `qst1_...` session ticket to the clipboard |
| | `Tab` | Move focus between Controls, Viewers, and Logs (for scrolling) |
| | `l` | Collapse or expand the log panel |
| | `?` | Show or hide the keyboard shortcut guide |
| | `q` | Quit QuicStreamer and close the session |

Mouse clicks and scroll wheels also work across the Copy button, settings rows, viewer list, and log panel.

### Command-line flags and headless mode

You can override saved settings from the command line or run without the terminal interface:

```bash
quicstreamer-host \
  --codec av1 \
  --encoder vaav1enc \
  --rate-control cbr \
  --bitrate 8000 \
  --width 1920 --height 1080 --fps 60 \
  --audio-bitrate 128
```

| Flag | What it does |
| :--- | :--- |
| `--codec <av1\|h265\|h264\|vp9>` | Set the video format (`hevc` also works for `h265`) |
| `--encoder <NAME>` | Choose a specific GStreamer encoder (for example `vaav1enc` or `vah264enc`) |
| `--rate-control <cbr\|vbr\|cqp\|qvbr>` | Set the encoder rate-control mode |
| `--bitrate <KBPS>` | Set target video bitrate in kbps (`100` to `2048000`) |
| `--qp <0..255>` / `--speed <N>` | Set quantization quality (`CQP`/`QVBR`) or encoder speed preset |
| `--width <PX>` / `--height <PX>` | Cap output resolution (keeps your screen's aspect ratio) |
| `--fps <1..240>` | Set target frame rate |
| `--audio-default-sink` | Capture default system output audio |
| `--audio-target <NAME>` | Capture a specific PipeWire app, sink, or mic (repeat the flag to mix several) |
| `--no-audio` | Stream video only |
| `--audio-bitrate <KBPS>` | Set Opus stereo audio bitrate in kbps (`4` to `650`) |
| `--auto-start` | Keep the terminal UI, but start streaming right away |
| `--no-tui` (or `--headless`) | Run without the terminal UI and start streaming immediately |
| `--restore` | Reuse the saved desktop portal permission token instead of prompting again |
| `--save-config` | Save command-line overrides to `~/.config/quicstreamer/config.toml` |
| `--ticket-file <PATH>` | Write the `qst1_...` ticket to a private (`0600`) file on startup |
| `--log-file <PATH>` | Append detailed `debug` logs to a file (respects `RUST_LOG` if set) |

---

## Build from source

QuicStreamer is a Rust workspace made up of three crates:

- **`crates/qs-proto`** — Shared protocol: `qst1_...` session tickets, constant-time token checks, control messages, and media frame headers.
- **`crates/qs-receiver` (`quicstreamer-rx`)** — Cross-platform pure-Rust receiver and embedded WebCodecs + `AudioWorklet` browser player.
- **`crates/qs-sender` (`quicstreamer-host`)** — Linux Wayland host, Ratatui terminal interface, PipeWire audio picker, and GStreamer capture/encoding pipelines.

### Build the receiver (macOS, Windows, Linux)

You only need the Rust toolchain:

```bash
cargo build --release -p qs-receiver
```

### Build the host (Linux)

Install `pkg-config` and the GStreamer 1.0 base development headers first (on Ubuntu or Debian: `sudo apt install pkg-config libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev`), then run:

```bash
cargo build --release -p qs-sender
```

---

## Run tests

If you have [`just`](https://github.com/casey/just) installed, you can run the project's test suites directly:

```bash
just qa-fast     # Formatting, strict Clippy lints, unit and UI tests, receiver dependency check
just qa-net      # Stream framing, Standby <-> Live transitions, and slow-viewer isolation over Iroh
just qa-tui      # Terminal layout snapshots and interactive PTY session tests
just qa-gpu      # Local hardware and CPU encoder matrix plus Opus tests
just qa-e2e      # End-to-end Chromium WebCodecs browser tests (run 'just qa-browser-setup' once first)
just qa-kani     # Formal verification of protocol framing bounds and epoch wraparound
just qa-deny     # Dependency security, license, and source audit
just qa-mutants  # Mutation testing on core protocol logic
```

## License

MIT
