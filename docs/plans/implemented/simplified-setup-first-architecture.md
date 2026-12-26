# Simplified Configure-First, Persistent-Ticket Architecture

## Goal
Replace the complex hot-swap `tee` / `VideoReconciler` / ABR / mid-stream codec-switching pipeline with a simple, reliable **Configure-First, Persistent-Ticket (`Standby` ↔ `Live`)** architecture while adopting the adapted `AGENTS.md` engineering guidelines.

## Design Decisions
1. **Configure before streaming:** Codec, encoder backend, rate control, fixed bitrate, QP, speed preset, resolution cap, FPS, audio source, and audio bitrate are chosen in `Setup` and stay immutable during `Live`.
2. **Persistent session ticket (`Standby` ↔ `Live`):** The Iroh `BroadcastServer` binds once at host startup. Stopping a stream broadcasts `ServerControl::StreamStandby`, tears down the linear GStreamer pipelines and ScreenCast portal session, and returns the host to `Setup` with the **same `SessionTicket`**. Viewers stay connected in `Standby` and automatically resume when the host starts streaming again with new parameters.
3. **Reject incompatible viewers:** When a viewer connects during `Live` (or is waiting in `Standby` when `Live` starts) without support for the chosen codec, the host rejects them cleanly with `ServerControl::Rejected { reason }`.
4. **Fixed bitrate only:** Removes `AbrController`, `AbrConfig`, and live encoder bitrate mutations.
5. **Linear GStreamer pipeline:** Removes `tee`, `errorignore`, candidate branches, `BranchMode`, `BusBranchRegistry`, and `VideoReconciler`. Uses one linear zero-copy chain (`pipewiresrc` or synthetic → `queue` → `videorate` → `vapostproc`/`videoconvert`+`videoscale` → `capsfilter` → `[vulkanupload]` → `encoder` → `parser` → `capsfilter` → `appsink`).
6. **Soft audio mute during `Live`:** Toggling `[m]` drops encoded audio frames without stopping or restarting PipeWire.
7. **Reliable QUIC unidirectional streams & relaxed buffering:** Video and audio travel over two separate reliable QUIC unidirectional streams (`MediaKind::Video` and `MediaKind::Audio`) using 24-byte length-prefixed `MediaFrameHeader` framing (`MAX_VIDEO_FRAME_BYTES = 4 MiB`, `MAX_AUDIO_FRAME_BYTES = 64 KiB`). Removes unreliable datagram fragmentation and the 2,678-line `FrameReassembler`. Replaces them with `VideoSessionGate` (monotonic `SessionEpoch` filtering and keyframe gating on epoch change) and generous bounded buffers (`video_tx = 64`, `audio_tx = 64`, per-viewer send queues `64`, GStreamer `queue max-size-buffers=4`, `appsink max-buffers=4`, audio worklet ~100ms target / ~240ms trim / ~300ms max).
8. **Overflow recovery:** `VideoFrameForwarder` tracks `needs_keyframe`; the host event loop always drains stale queued frames **before** calling `force_keyframe()`.
9. **Strict verification & quality:** `[lints] workspace = true`, `#![forbid(unsafe_code)]` in production crates, strict `clippy`, 3-state `Origin`/`Host` header parsing, `CancellationToken` shutdown, separate `tests.rs` files, `proptest`, `kani`, `cargo-mutants`, `cargo-deny`, all 5 QA tiers, and `/codebase-review-loop` convergence.

## Deviations from Original Plan (Implemented & Verified)

1. **Toolchain pin (`1.100.1`):** `rust-toolchain.toml`, `Cargo.toml` (`rust-version`), and `.github/workflows/ci.yml` stay aligned at `1.100.1` so offline builds work consistently without attempting rustup syncs for `1.101.0`.
2. **Protocol & framing hardening (`crates/qs-proto`):**
   - Added 4-way RFC 1982 ordering (`EpochOrder`) and `EpochUpdate::{Applied, Unchanged, IgnoredStale}` so half-range ambiguous epochs fail closed.
   - Replaced loose `Option` fields in `VideoSessionGate` with `GateState::Standby { last_epoch } | Live(LiveGateState)` and `CodecAuthority::{Provisional, Confirmed}` (promoting `Provisional -> Confirmed` on matching control confirmation while blocking conflicting `Confirmed` updates).
   - Added `UNI_STREAM_PREFACE_LEN = 3` (`encode_uni_stream_preface` / `decode_uni_stream_preface` carrying `[kind, epoch_be_hi, epoch_be_lo]`) instead of a 1-byte kind tag so stale/reordered uni-streams across fast restarts can never evict a newer live reader.
   - Added `TuScan::{Empty, HasSequenceHeader, ValidWithoutSequenceHeader, Malformed}` in `codec.rs` to reject empty, sizeless, and malformed AV1 temporal units before splicing sequence headers.
   - Split `SessionTicketBody` out of `SessionTicket` so pre-body version checks do not depend on field ordering.
   - Added `ServerControl::AudioMuteChanged { muted }` and `VideoSessionGate::accept_audio_frame` (strict `EpochOrder::Equal` gating) plus symmetric wire-byte accounting with a private `record_wire_bytes` helper.
   - Expanded `cargo kani -p qs-proto --lib` from 2 harnesses to **6 harnesses** (`header_decode_roundtrip_and_bounds`, `session_epoch_rfc1982_antisymmetry`, `video_session_gate_rejects_older_ambiguous_and_mismatched_codec`, `accept_audio_frame_gates_strictly_on_live_equal_epoch`, `standby_rejects_same_older_and_ambiguous_epochs`, `set_expected_rejects_older_and_ambiguous_epochs`).
3. **Host server & lifecycle hardening (`crates/qs-sender/src/server.rs`, `main.rs`):**
   - Split viewer control egress into `ViewerControlTx` (`LifecycleMsg` queue, rate-limited `pong_tx`, `watch` channel for `HostStats`) plus a dedicated `oneshot::Sender<String>` `reject_tx` on `ViewerHandle` so terminal `ServerControl::Rejected` messages cannot be dropped or pre-empted by `session_cancel` on saturated queues.
   - Narrowed the lifecycle queue to `LifecycleMsg` so `ServerControl::Rejected` is unrepresentable on that channel, and added `WriterExit` + `LifecycleSendResult` for coupled reader/writer teardown on control write failures.
   - Added `reserve_epoch()` + `enter_live_with_epoch()` so capture/encoder pipelines initialize before viewers transition out of `Standby`.
   - Scoped `spawn_uni_stream_writer` cancellation to `self.session_cancel`, racing `cancel.cancelled()` against both preface and frame `write_all` calls and calling `stream.reset(0u32.into())` on mid-write cancellation.
   - Added `RestoreTokenUpdate::{Unchanged, Set(Option<String>)}` so `cfg.restore_token` stays synchronized with `disk_cfg` (supporting portal token rotation and revocation while leaving synthetic sessions untouched).
   - Derived `has_active_audio()` from `audio_pipe.is_some()` and synced `server.set_audio_muted(false)` inside the active-epoch guard on audio Error/EOS.
   - Added strict CLI `--audio-target` blank validation in `main.rs` while keeping `resolve_audio_targets` blank-skipping for saved config compatibility, and passed `&ValidatedHostConfig` to `resolve_initial_audio`.
4. **Media, portal & config hardening (`pipeline.rs`, `portal.rs`, `audio_pw.rs`, `config.rs`):**
   - Used `sink_pad.push_event` with conditional `src_pad.send_event` fallback in `force_keyframe()` (eliminating upstream-event GStreamer warnings).
   - Replaced positional booleans in `build_raw_video_caps_for_format` with `VaPostproc` and `CaptureSourceKind` enums.
   - Added `set_i32_prop_clamped` (never clamping negative values onto `ParamSpecUInt`, preserving `svtav1enc` `crf = -1`) and `set_enum_or_flags_nick_checked` (handling both `GEnum` and `GFlags`, preserving `x264enc` `tune=zerolatency`).
   - Added `race_cancel` across all portal D-Bus awaits, bounded `DBUS_CLOSE_TIMEOUT = 1500ms`, caller-side close on every `start_live_session_inner` error, and a non-panicking `Handle::try_current()` fallback close in `ScreenCastSession::drop`.
   - Switched `run_command_bounded_with_limit` to a single shared `Instant` deadline with `timeout_at`.
   - Added `write_secret_atomic` (`create_new(true)`, `0o600`, unique suffix, ownership-tracked cleanup guard, Unix parent-dir `sync_all()`), and `metadata()` pre-check in `HostConfig::load_from` to fail closed on FIFOs without blocking.
5. **Receiver & UI hardening (`crates/qs-receiver`, `qa/browser/e2e.mjs`):**
   - Added `ConnectionSharedState`, separate `uni_task: Option<JoinHandle<TaskExit>>` guarded by `cancel.child_token().drop_guard()` and non-starving `biased;` arm ordering, `ActiveReader` epoch gating (`should_replace_reader`), and `drain_terminal_events`.
   - Failed closed on empty `supported_video` across `player.js`, `web.rs::parse_video_codecs`, `run_receiver_session`, and `handshake`.
   - Enforced 3-state `parseTicketStateFromHash` in `ws.onopen`, strict `parseSessionEpoch(0..=0xffff)`, unified `resetToOverlayView`, `resetStatsHud()`, and `lastErrorText` reset on non-error status updates.
   - Hardened `qa/browser/e2e.mjs` with bounded `createTailBuffer(4096)` host logs, shared `formatFailureDetail`, exact `isMissingEncoderLog` matching, `escapeMdCell` slice-before-escape, reconnect motion checks, and `4.00 -> 6.00 Mbps` reconfigure/restart verification.
6. **Offline advisory DB:** `/home/e/.cargo/advisory-dbs` is absent in the offline sandbox, so `cargo deny --locked --offline check bans licenses sources` was verified locally while `advisories` runs in online CI.
