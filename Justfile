set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Fast CI-matching checks (fmt, clippy, check, unit/loopback/UI tests, receiver dep purity)
qa-fast:
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo check --workspace --all-targets
    cargo test -p qs-proto -p qs-receiver
    cargo test -p qs-sender -- --skip hardware_ --skip opusenc_
    node --test crates/qs-receiver/tests/ui.test.mjs
    ! cargo tree -p qs-receiver | grep -iE 'ratatui|crossterm|gstreamer|zbus|pipewire'

# Simulated network impairment, ABR recovery, and Iroh loopback integration tests
qa-net:
    cargo test -p qs-sender --test network_impairment --test loopback_iroh

# Golden TestBackend layout checks + real PTY interactive TUI tests
qa-tui:
    cargo test -p qs-sender --lib tui::
    cargo test -p qs-sender --test tui_pty

# Local GPU / hardware encoder capability matrix (auto-discovers VA-API, Vulkan, CPU)
qa-gpu:
    cargo test -p qs-sender --test gpu_matrix -- --nocapture
    cargo test -p qs-sender --lib hardware_
    cargo test -p qs-sender --lib opusenc_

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
