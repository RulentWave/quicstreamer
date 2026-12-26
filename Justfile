set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Fast CI-matching checks (fmt, strict clippy, check, unit/UI tests, receiver dep purity)
qa-fast:
    cargo fmt --all -- --check
    cargo clippy --lib --bins --all-features -- -D warnings -D clippy::wildcard_enum_match_arm -D clippy::match_wildcard_for_single_variants -D clippy::unwrap_used -D clippy::indexing_slicing
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo check --workspace --all-targets
    cargo test -p qs-proto -p qs-receiver
    cargo test -p qs-sender -- --skip hardware_ --skip opusenc_
    node --test crates/qs-receiver/tests/ui.test.mjs
    tree="$(cargo tree -p qs-receiver)" && ! printf '%s\n' "$tree" | grep -qiE 'ratatui|crossterm|gstreamer|zbus|pipewire'
    tc="$(sed -n 's/^channel = "\([^"]*\)"$/\1/p' rust-toolchain.toml)"; test -n "$tc"; grep -Fqx "rust-version = \"$tc\"" Cargo.toml; for wf in .github/workflows/ci.yml .github/workflows/release.yml; do refs="$(sed -nE 's/^[[:space:]]*(-[[:space:]]*)?uses:[[:space:]]*(dtolnay\/rust-toolchain@[^[:space:]#]+).*/\2/p' "$wf")"; test -n "$refs"; while IFS= read -r ref; do test "$ref" = "dtolnay/rust-toolchain@$tc" || { echo "Mismatch in $wf: $ref (expected dtolnay/rust-toolchain@$tc)" >&2; exit 1; }; done <<< "$refs"; done

# Reliable uni-stream framing bounds, Standby <-> Live loopback, slow-viewer isolation
qa-net:
    cargo test -p qs-sender --test network_impairment --test loopback_iroh

# Golden TestBackend TUI layout checks + real PTY interactive host tests
qa-tui:
    cargo test -p qs-sender --lib tui::
    cargo test -p qs-sender --test tui_pty

# Local GPU / hardware encoder capability matrix (serialized to avoid VCN context resets)
qa-gpu:
    cargo test -p qs-sender --test gpu_matrix -- --nocapture --test-threads=1
    cargo test -p qs-sender --lib hardware_ -- --test-threads=1
    cargo test -p qs-sender --lib opusenc_

# Formal verification of qs-proto framing bounds & RFC 1982 wraparound
qa-kani:
    cargo kani -p qs-proto --lib

# Dependency advisories, bans, licenses, and sources audit
qa-deny:
    cargo deny --locked check advisories bans licenses sources

# Mutation testing on core parsing/decision/state-machine modules
qa-mutants:
    cargo mutants -p qs-proto -f crates/qs-proto/src/media.rs -f crates/qs-proto/src/codec.rs -f crates/qs-proto/src/control.rs

# One-time setup for isolated Playwright Chromium browser E2E suite
qa-browser-setup:
    npm --prefix qa/browser install
    npx --prefix qa/browser playwright install chromium

# Full-stack browser E2E: synthetic host -> Iroh -> receiver -> Chromium WebCodecs
qa-e2e:
    @test -d qa/browser/node_modules || { echo "Run 'just qa-browser-setup' first."; exit 1; }
    cargo build -p qs-sender -p qs-receiver
    node qa/browser/e2e.mjs

# Run all QA tiers and write a timestamped Markdown summary report to target/qa-reports/
qa-all:
    ./qa/run-qa.sh
