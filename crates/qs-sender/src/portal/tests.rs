#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::fd::AsRawFd;

use super::*;

/// Sample D-Bus sender segment used in request-path formatting tests.
const SAMPLE_SENDER: &str = "1_42";
/// Sample handle token used in request-path formatting tests.
const SAMPLE_HANDLE: &str = "qs_start_1";

#[test]
fn parses_stream_size_and_restore_token_transitions() {
    assert_eq!(parse_stream_size(None), (None, None));
    assert_eq!(parse_stream_size(Some((0, 0))), (None, None));
    assert_eq!(parse_stream_size(Some((0, 1080))), (None, None));
    assert_eq!(parse_stream_size(Some((1920, 0))), (None, None));
    assert_eq!(parse_stream_size(Some((-1, 1080))), (None, None));
    assert_eq!(parse_stream_size(Some((1920, -1))), (None, None));
    assert_eq!(
        parse_stream_size(Some((1920, 1080))),
        (Some(1920), Some(1080))
    );

    assert_eq!(
        resolve_restore_token(Some("abc".into())).as_deref(),
        Some("abc")
    );
    assert_eq!(resolve_restore_token(Some("  ".into())), None);
    assert_eq!(resolve_restore_token(None), None);
    assert_eq!(
        expected_request_path(SAMPLE_SENDER, SAMPLE_HANDLE),
        "/org/freedesktop/portal/desktop/request/1_42/qs_start_1"
    );
}

#[tokio::test]
async fn acquire_pw_fd_moves_initial_once_then_opens_fresh_without_dup() {
    let (sock_a, _sock_b) = std::os::unix::net::UnixStream::pair().unwrap();
    let initial_fd: OwnedFd = sock_a.into();
    let initial_raw = initial_fd.as_raw_fd();
    let mut slot = Some(initial_fd);
    let mut calls = 0u32;

    let first = acquire_pw_fd_with(&mut slot, || {
        calls += 1;
        async { Err(anyhow!("should not be called")) }
    })
    .await
    .unwrap();
    assert_eq!(calls, 0);
    assert!(slot.is_none());
    assert_eq!(first.as_raw_fd(), initial_raw);
    drop(first);

    let second = acquire_pw_fd_with(&mut slot, || {
        calls += 1;
        async {
            let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
            Ok(a.into())
        }
    })
    .await
    .unwrap();
    assert_eq!(calls, 1);

    let third = acquire_pw_fd_with(&mut slot, || {
        calls += 1;
        async {
            let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
            Ok(a.into())
        }
    })
    .await
    .unwrap();
    assert_eq!(calls, 2);
    assert_ne!(second.as_raw_fd(), third.as_raw_fd());

    let err = acquire_pw_fd_with(&mut slot, || {
        calls += 1;
        async { Err(anyhow!("portal closed")) }
    })
    .await;
    assert!(err.is_err());
    assert_eq!(calls, 3);
    assert!(slot.is_none());
}

#[tokio::test]
async fn race_cancel_handles_precancel_midflight_timeout_and_ready() {
    // Ready
    let (_tx, mut rx) = tokio::sync::watch::channel(false);
    let ready = race_cancel(&mut rx, Some(Duration::from_secs(1)), async { 42u32 }).await;
    assert_eq!(ready, RaceOutcome::Ready(42));

    // Pre-cancelled
    let (tx, mut rx) = tokio::sync::watch::channel(true);
    let pre = race_cancel(&mut rx, Some(Duration::from_secs(1)), async { 7u32 }).await;
    assert_eq!(pre, RaceOutcome::Cancelled);
    drop(tx);

    // Cancelled mid-flight
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = tx.send(true);
    });
    let mid = race_cancel(
        &mut rx,
        Some(Duration::from_secs(5)),
        std::future::pending::<u32>(),
    )
    .await;
    assert_eq!(mid, RaceOutcome::Cancelled);
    trigger.await.unwrap();

    // Timeout
    let (_tx, mut rx) = tokio::sync::watch::channel(false);
    let timed = race_cancel(
        &mut rx,
        Some(Duration::from_millis(20)),
        std::future::pending::<u32>(),
    )
    .await;
    assert_eq!(timed, RaceOutcome::TimedOut);
}
