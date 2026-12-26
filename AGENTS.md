# QuicStreamer Engineering Guidelines (`AGENTS.md`)

QuicStreamer is a low-latency P2P gaming and screen-streaming platform built in Rust (Linux Wayland/PipeWire/VA-API host to macOS, Windows, and Linux WebCodecs browser viewers over Iroh QUIC reliable unidirectional streams).

The host uses a **Configure-First, Persistent-Ticket (`Standby` ↔ `Live`)** architecture: stream parameters (codec, encoder, rate control, fixed bitrate, QP, speed preset, resolution cap, FPS, audio source, audio bitrate) are configured before streaming starts and stay immutable while `Live`. Stopping a stream returns viewers to `Standby` on the **same session ticket** so parameters can be changed cleanly without hot-swapping live encoder branches. Video and audio travel over separate **reliable QUIC unidirectional streams** with length-prefixed framing and generous bounded buffers so transient network jitter causes brief buffering rather than frame corruption or `0 kbps` stalls.

## 1. Safety, Types & Error Handling
- **Workspace lints:** Every crate must inherit `[lints] workspace = true` (`unsafe_code = "deny"` workspace-wide) and declare `#![forbid(unsafe_code)]` at the top of `src/lib.rs` and `src/main.rs`. Only POSIX PTY integration tests (`crates/qs-sender/tests/tui_pty.rs`) may use scoped `#[allow(unsafe_code)]` with justification.
- **No panics or silent fallbacks in production code:** Outside `#[cfg(test)]`, never use `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, `unimplemented!()`, `dbg!()`, unchecked indexing (`slice[i]`), or lossy `as` casts. Propagate errors explicitly via typed `thiserror` enums or safe checked conversions (`try_from`, `.get()`, `saturating_*`, `checked_*`).
- **Parse, don't validate:** Push boundary validation into constructors (`TryFrom` / `new() -> Result<Self, E>`) so downstream logic operates only on valid domain types.
- **Eliminate boolean blindness:** Never accept 2+ raw `bool` parameters in a function signature or store loosely coupled flags in a struct. Model mutually exclusive states and modes as explicit `enum`s and validated newtypes.
- **Three-state security parsing:** Never use `Option<T>` to parse security-sensitive headers, credentials, or selectors where malformed or duplicate inputs must fail closed instead of looking absent (model as `HeaderState::Absent` / `Valid(T)` / `InvalidOrDuplicate`).
- **Make protocol & security invariants unrepresentable:** Encode protocol and UI states via explicit enums and newtypes (`SessionEpoch`, `ServerStreamState::Standby | Live(LiveSession)`, `StreamWelcome::Standby | Live { .. }`, `AppPhase::Setup | Starting | Live`, `EncoderProfile`, `BitrateKbps`, `Fps`, `Dimensions`) rather than loose booleans, strings, or nullable tuples.

## 2. Pattern Matching & Decision Hygiene
- **Exhaustive domain matching:** Never use catch-all wildcards (`_ =>`) on project-owned enums so future variant additions fail compilation rather than silently falling through.
- **Flat, inspectable `match` arms:** Avoid compound boolean expressions in `if` match guards (`if a || b && !c`). Extract non-trivial predicates into pure, named helper functions or match over explicit enum tuples.
- **Zero dead or redundant clauses:** Every `match` arm, OR-pattern branch (`A | B`), and boolean sub-expression must be reachable and necessary.

## 3. Security & Process Invariants
- **Constant-time authentication:** Verify `SessionToken` via `subtle::ConstantTimeEq` before registering any viewer or mutating server state. Redact `SessionToken` and `SessionTicket` in `Debug` implementations.
- **Strict loopback web server origin policy:** In `qs-receiver`, parse both `Host` and `Origin` headers with fail-closed 3-state parsing (`Absent` / `Valid` / `InvalidOrDuplicate`) on the `127.0.0.1` HTTP/WebSocket server. Reject foreign, cross-host, malformed, or duplicate headers (`403 Forbidden`). Set strict security headers on static routes.
- **No raw shell interpolation:** Spawn helper commands (`pw-dump`, `wl-copy`) via explicit `program` + `args` (`Command::new(program).args(args)`). Never pass untrusted input through `sh -c`, `cmd /C`, or string interpolation.
- **Process cleanup & bounded stdout:** Configure child processes with `kill_on_drop(true)` and explicitly kill and reap (`kill().await` + `wait().await`) on timeout or cancellation. Bound stdout/stderr reads from helper processes.
- **Hardened config & secret I/O:** Bound config file reads before parsing. Write config files containing `restore_token` atomically with `0o600` permissions on Unix.
- **Single-use PipeWire FDs:** Move the initial PipeWire remote FD out of `ScreenCastSession::acquire_pw_fd` once and request fresh FDs via `OpenPipeWireRemote` for any subsequent session—never `dup()` a PipeWire socket FD.
- **Receiver dependency purity:** `qs-receiver` must never depend on `ratatui`, `crossterm`, `gstreamer`, `zbus`, or `pipewire` (enforced by CI and `just qa-fast`).
- **Fail closed on ambiguity & incompatibility:** Reject viewers whose `supported_video` does not include the host's chosen codec with a clear `ServerControl::Rejected { reason }` message. Reject unsupported protocol versions before decoding message bodies.

## 4. Concurrency & Backpressure
- **Bounded channels only:** Use `tokio::sync::mpsc::channel` with explicit capacities so slow consumers apply backpressure rather than unbounded memory growth.
- **Structured shutdown:** Propagate `tokio_util::sync::CancellationToken` through servers, accept loops, viewer tasks, and session lifecycles for deterministic cleanup.
- **Lock discipline:** Never hold a `std::sync` or `tokio::sync` lock guard across an `.await` point; clone senders or metadata and release the lock first.
- **Monotonic viewer IDs & session epochs:** Track a monotonic `viewer_id` so stale disconnect cleanup never evicts a newer session, and a monotonic `SessionEpoch` (RFC 1982 wraparound) so stale frames from prior `Live` sessions on the same persistent ticket are cleanly dropped.
- **Overflow recovery:** Non-blocking video frame forwarding gates deltas on `TrySendError::Full`, sets `needs_keyframe`, and the event loop **drains stale queued frames before calling `force_keyframe()`**.
- **Independent slow-viewer backpressure:** Each viewer gets separate bounded queues for reliable `Video` and `Audio` QUIC unidirectional streams (`capacity = 64`), so a slow viewer drops deltas until the next keyframe without stalling healthy viewers or audio.

## 5. Performance Hygiene
- **Immutable owned slices & strings:** Prefer `Arc<[T]>` over `Vec<T>` and `Arc<str>` over `String` (or `Box<[T]>` / `Box<str>` when not shared) for owned data that does not need mutation—especially configs, metadata, and values cloned across async tasks.
- **Shared encoded frame buffers:** Encode each framed media payload into a single `Bytes` buffer and clone the handle across connected viewers on fan-out.
- **Zero-copy capture path:** Preserve `memory:VAMemory` / `memory:DMABuf` negotiation in `vapostproc` + VA-API encoders with clean fallback to system memory for Vulkan and CPU encoders.

## 6. Testing & Behavioral Verification
- **Subpattern independence (MC/DC):** For compound booleans, multi-arm `match` expressions, OR-patterns, ranges, or guards, write tests proving each refutable subpattern, boundary, and guard clause can independently flip the outcome while other inputs are held constant.
- **Exhaustive finite matrices:** When a decision function takes small finite enums (total combinations `<= 256`), test the full Cartesian product against a clear specification or oracle.
- **Property tests for open domains:** Use `proptest` invariants for integers, strings, slices, or state-transition sequences rather than relying only on fixed examples.
- **No tautological tests:** Assert externally observable outputs or state transitions; never mirror implementation branching inside the test body. Test modules may locally allow `clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic`, and `clippy::indexing_slicing` when concise assertions aid readability.
- **Separate unit test files & named fixtures:** Keep unit test modules in their own file (`#[cfg(test)] mod tests;` resolving to `<module>/tests.rs`, or `tests.rs` inside directory modules) rather than inline `mod tests { ... }` blocks, and hoist shared test vectors or placeholder constants into documented `const`s at the top of the test file.
- **CI test naming:** Prefix tests requiring local GPU/video encoders with `hardware_` and Opus encoder tests with `opusenc_` so CI runs all non-hardware tests cleanly (`--skip hardware_ --skip opusenc_`).

## 7. Mandatory Verification Gate
Before marking any task complete or opening a PR, run and pass all checks with zero warnings:

1. `cargo fmt --all -- --check`
2. `cargo clippy --lib --bins --all-features -- -D warnings -D clippy::wildcard_enum_match_arm -D clippy::match_wildcard_for_single_variants -D clippy::unwrap_used -D clippy::indexing_slicing`
3. `cargo clippy --workspace --all-targets --all-features -- -D warnings`
4. `just qa-fast` (fmt, clippy, check, `qs-proto` + `qs-receiver` tests, CI-safe `qs-sender` tests, `ui.test.mjs`, receiver dependency purity)
5. `just qa-net` (reliable uni-stream framing bounds, loss/stall recovery, slow-viewer isolation, and Iroh loopback)
6. `just qa-tui` (golden `TestBackend` layout checks and real PTY Setup ↔ Live ↔ Standby ↔ Live tests)
7. `just qa-gpu` (auto-discovered VA-API, Vulkan, CPU encoder matrix, `hardware_`, and `opusenc_` tests)
8. `just qa-e2e` (Playwright Chromium WebCodecs E2E: H.264, VP9, AV1, soft mute, incompatible-viewer rejection, Stop → Reconfigure → Restart on same ticket)
9. **If `cargo-mutants` is installed** and decision, parsing, or state-machine logic changed: run `cargo mutants` on modified core files and kill all non-equivalent surviving mutants.
10. **If `kani` harnesses exist:** run `cargo kani -p qs-proto --lib` to verify framing bounds and wraparound invariants.
11. **Pinned toolchain & dependency check:** Keep `rust-toolchain.toml`, `Cargo.toml` (`rust-version`), `.github/workflows/ci.yml`, and `.github/workflows/release.yml` aligned, and run `cargo deny --locked check advisories bans licenses sources` against `deny.toml` on dependency changes.

Fix underlying type design, logic, or test gaps when a check fails—never add `#[allow(...)]` or weaken assertions without an explicit inline justification comment.

- **Root-cause triage after reviews:** When fixing review findings or bugs, evaluate whether better architecture, tighter types, or stronger regression/property tests can eliminate the entire bug class rather than patching only the reported instance.

## 8. Plans & Documentation
- **Archive finished plans:** Keep active plans in `docs/plans/`. Once a plan is implemented and verified, move it to `docs/plans/implemented/` and commit it. Every step must note how the result differs from the plan if applicable. Do not link to plans from the README, code, or other lasting docs.
- **No stray TODOs:** Record deferred work cleanly (e.g. GitHub issues) rather than leaving `TODO`/`FIXME` comments in source files.
