#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use proptest::prelude::*;

use super::*;

/// Baseline encoded media payload bytes used across roundtrip checks.
const SAMPLE_PAYLOAD: &[u8] = &[1, 2, 3, 4];
/// Baseline timestamp in microseconds.
const SAMPLE_PTS_US: u64 = 987_654_321;

#[test]
fn media_payload_roundtrip_and_rejects_short() {
    let enc = MediaPayload::encode(
        MediaKind::Video,
        true,
        SessionEpoch(42),
        SAMPLE_PTS_US,
        SAMPLE_PAYLOAD,
    );
    let (kind, key, epoch, pts, data) = MediaPayload::decode(&enc.0).unwrap();
    assert_eq!(kind, MediaKind::Video);
    assert!(key);
    assert_eq!(epoch, SessionEpoch(42));
    assert_eq!(pts, SAMPLE_PTS_US);
    assert_eq!(data, SAMPLE_PAYLOAD);

    // Non-key video and audio roundtrips.
    let enc_nk = MediaPayload::encode(MediaKind::Video, false, SessionEpoch(7), 10, SAMPLE_PAYLOAD);
    let (k2, key2, ep2, pts2, d2) = MediaPayload::decode(&enc_nk.0).unwrap();
    assert_eq!(
        (k2, key2, ep2, pts2, d2),
        (MediaKind::Video, false, SessionEpoch(7), 10, SAMPLE_PAYLOAD)
    );

    let enc_aud = MediaPayload::encode(MediaKind::Audio, true, SessionEpoch(9), 20, SAMPLE_PAYLOAD);
    let (ka, keya, epa, ptsa, da) = MediaPayload::decode(&enc_aud.0).unwrap();
    assert_eq!(
        (ka, keya, epa, ptsa, da),
        (MediaKind::Audio, true, SessionEpoch(9), 20, SAMPLE_PAYLOAD)
    );

    // Reserved flag bit rejected.
    let mut bad_flags = enc.0.to_vec();
    bad_flags[1] = 0x02;
    assert!(MediaPayload::decode(&bad_flags).is_none());

    assert!(MediaPayload::decode(&[1, 0, 0, 0, 0, 0]).is_none());
    assert!(MediaPayload::decode(&[1; WS_MEDIA_HEADER_LEN - 1]).is_none());
    assert!(MediaPayload::decode(&[9; WS_MEDIA_HEADER_LEN]).is_none());

    // SessionOptions Debug redacts ticket.
    let opts = SessionOptions {
        ticket: "qst1_secret_ticket_xyz".into(),
        viewer_name: Some("Bob".into()),
        supported_video: vec![VideoCodec::H264],
        supported_audio: vec![AudioCodec::Opus],
        use_relays: false,
    };
    let dbg = format!("{opts:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains("qst1_secret_ticket_xyz"));
}

#[test]
fn reconnect_backoff_grows_caps_and_resets() {
    let mut b = ReconnectBackoff::new(500, 2_000);
    assert_eq!(b.next_delay(), Duration::from_millis(500));
    assert_eq!(b.next_delay(), Duration::from_millis(1_000));
    assert_eq!(b.next_delay(), Duration::from_millis(2_000));
    assert_eq!(b.next_delay(), Duration::from_millis(2_000));
    b.reset();
    assert_eq!(b.next_delay(), Duration::from_millis(500));
}

#[test]
fn ping_tracker_ewma_ignores_unknown_and_bounds_map() {
    let mut pt = PingTracker::default();
    let t0 = Instant::now();
    assert_eq!(pt.rtt_ms(), None);
    assert_eq!(pt.record_pong(999, t0), None);

    pt.record_ping(1, t0);
    assert_eq!(pt.record_pong(1, t0 + Duration::from_millis(40)), Some(40));
    assert_eq!(pt.record_pong(1, t0 + Duration::from_millis(100)), None);

    pt.record_ping(2, t0);
    // 0.7 * 40 + 0.3 * 100 = 28 + 30 = 58
    assert_eq!(pt.record_pong(2, t0 + Duration::from_millis(100)), Some(58));

    for n in 0..(u64::try_from(MAX_PENDING_PINGS).unwrap() + 5) {
        pt.record_ping(100 + n, t0 + Duration::from_millis(n));
    }
    assert_eq!(pt.pending.len(), MAX_PENDING_PINGS);
    // Oldest entries (100..105) were evicted; newest retained.
    assert!(!pt.pending.contains_key(&100));
    assert!(pt.pending.contains_key(&120));
    // Re-recording an existing nonce at capacity does NOT evict another entry.
    pt.record_ping(120, t0 + Duration::from_millis(50));
    assert_eq!(pt.pending.len(), MAX_PENDING_PINGS);
    // Backward clock skew saturates sample to 0ms: EWMA(58, 0) = (7*58 + 5)/10 = 41.
    pt.record_ping(200, t0 + Duration::from_secs(10));
    assert_eq!(pt.record_pong(200, t0), Some(41));
}

#[test]
fn pli_signal_preserves_higher_priority_and_task_exit_maps_all_variants() {
    let sig = PliSignal::new();
    sig.trigger(KeyframeReason::Manual);
    sig.trigger(KeyframeReason::PacketLoss);
    assert_eq!(sig.take(), Some(KeyframeReason::Manual));
    assert_eq!(sig.take(), None);
    sig.trigger(KeyframeReason::Initial);
    sig.clear();
    assert_eq!(sig.take(), None);
    assert!(PliSignal::is_urgent(KeyframeReason::Initial));
    assert!(PliSignal::is_urgent(KeyframeReason::Manual));
    assert!(!PliSignal::is_urgent(KeyframeReason::DecoderReset));
    assert!(!PliSignal::is_urgent(KeyframeReason::PacketLoss));
    assert_eq!(PliSignal::decode(0), None);
    assert_eq!(PliSignal::decode(5), None);

    assert_eq!(
        map_task_exit(TaskExit::EventClosed, Duration::from_secs(10)),
        SessionExit::EventClosed
    );
    assert_eq!(
        map_task_exit(
            TaskExit::Rejected("incompatible codec".into()),
            Duration::from_secs(10)
        ),
        SessionExit::Rejected("incompatible codec".into())
    );
    assert_eq!(
        map_task_exit(TaskExit::Control("drop".into()), Duration::from_secs(2)),
        SessionExit::ConnectionLost {
            reason: "control: drop".into(),
            was_connected: false,
        }
    );
    assert_eq!(
        map_task_exit(
            TaskExit::MediaAccept("eof".into()),
            HEALTHY_SESSION_THRESHOLD
        ),
        SessionExit::ConnectionLost {
            reason: "media: eof".into(),
            was_connected: true,
        }
    );
    assert_eq!(
        map_task_exit(TaskExit::Writer("io".into()), Duration::from_secs(1)),
        SessionExit::ConnectionLost {
            reason: "writer: io".into(),
            was_connected: false,
        }
    );
    assert_eq!(
        validate_viewer_name(Some("  Alice  ")).unwrap().as_deref(),
        Some("Alice")
    );
    assert!(validate_viewer_name(Some(&"x".repeat(MAX_VIEWER_NAME_CHARS))).is_ok());
    assert!(validate_viewer_name(Some(&"x".repeat(MAX_VIEWER_NAME_CHARS + 1))).is_err());
    // Exact 64 4-byte emoji == 256 bytes (at exact char limit, allowed); 65 chars rejected.
    let multibyte = "🦀".repeat(MAX_VIEWER_NAME_CHARS);
    assert!(validate_viewer_name(Some(&multibyte)).is_ok());
    assert!(validate_viewer_name(Some(&"🦀".repeat(MAX_VIEWER_NAME_CHARS + 1))).is_err());
    // 100ms floor applied when elapsed is tiny.
    assert_eq!(compute_recv_kbps(1_250, Duration::from_millis(1)), 100);
    assert_eq!(compute_recv_kbps(125_000, Duration::from_secs(1)), 1_000);
}

#[tokio::test]
async fn media_readers_distinguish_full_from_closed_and_standby_resets_state() {
    use qs_proto::{MediaFrameHeader, write_media_frame};

    let (mut w, r) = tokio::io::duplex(4096);
    let hdr = MediaFrameHeader::try_new(
        MediaKind::Video,
        true,
        VideoCodec::H264.id(),
        SessionEpoch(1),
        1,
        SAMPLE_PAYLOAD.len(),
        10,
    )
    .unwrap();
    write_media_frame(&mut w, &hdr, SAMPLE_PAYLOAD)
        .await
        .unwrap();
    drop(w);

    let shared = Arc::new(ConnectionSharedState {
        viewer_count: AtomicU16::new(2),
        host_bitrate_kbps: AtomicU32::new(8000),
        decoded_fps: Arc::new(AtomicU16::new(60)),
        audio_muted: AtomicBool::new(true),
        active_codec: Mutex::new(Some(VideoCodec::H264)),
        video_gate: Mutex::new(VideoSessionGate::new()),
        pings: Mutex::new(PingTracker::default()),
        pli_signal: PliSignal::new(),
    });
    shared
        .video_gate
        .lock()
        .await
        .set_expected(VideoCodec::H264, SessionEpoch(1));

    let (video_tx, video_rx) = mpsc::channel(1);
    let dropped = Arc::new(AtomicU32::new(0));
    drop(video_rx);
    read_video_stream_with_shared(
        r,
        video_tx,
        Arc::clone(&shared),
        Arc::clone(&dropped),
        CancellationToken::new(),
    )
    .await;
    // Closed channel must NOT count dropped frames or trigger PLI.
    assert_eq!(dropped.load(Ordering::Relaxed), 0);
    assert_eq!(shared.pli_signal.take(), None);

    // Full video channel increments dropped, resets awaiting_keyframe, triggers PacketLoss PLI.
    let (mut w_full, r_full) = tokio::io::duplex(4096);
    write_media_frame(&mut w_full, &hdr, SAMPLE_PAYLOAD)
        .await
        .unwrap();
    drop(w_full);
    let (full_vtx, _full_vrx) = mpsc::channel(1);
    full_vtx
        .try_send(MediaPayload::encode(
            MediaKind::Video,
            true,
            SessionEpoch(1),
            1,
            b"prefill",
        ))
        .unwrap();
    read_video_stream_with_shared(
        r_full,
        full_vtx,
        Arc::clone(&shared),
        Arc::clone(&dropped),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
    assert!(shared.video_gate.lock().await.is_awaiting_keyframe());
    assert_eq!(shared.pli_signal.take(), Some(KeyframeReason::PacketLoss));

    // Audio reader: Full continues without exit; Closed exits cleanly.
    let (mut aw, ar) = tokio::io::duplex(4096);
    let ahdr = MediaFrameHeader::try_new(
        MediaKind::Audio,
        false,
        AudioCodec::Opus.id(),
        SessionEpoch(1),
        1,
        SAMPLE_PAYLOAD.len(),
        20,
    )
    .unwrap();
    write_media_frame(&mut aw, &ahdr, SAMPLE_PAYLOAD)
        .await
        .unwrap();
    write_media_frame(&mut aw, &ahdr, SAMPLE_PAYLOAD)
        .await
        .unwrap();
    drop(aw);
    let (atx, mut arx) = mpsc::channel(1);
    read_audio_stream_with_shared(ar, atx, Arc::clone(&shared), CancellationToken::new()).await;
    assert!(arx.try_recv().is_ok());

    let (mut aw2, ar2) = tokio::io::duplex(4096);
    write_media_frame(&mut aw2, &ahdr, SAMPLE_PAYLOAD)
        .await
        .unwrap();
    drop(aw2);
    let (atx2, arx2) = mpsc::channel(1);
    drop(arx2);
    read_audio_stream_with_shared(ar2, atx2, Arc::clone(&shared), CancellationToken::new()).await;

    // Standby helper clears decoded_fps, muted, bitrate, codec, and pending PLI.
    shared.pli_signal.trigger(KeyframeReason::Manual);
    shared.enter_standby(1).await;
    assert_eq!(shared.viewer_count.load(Ordering::Relaxed), 1);
    assert_eq!(shared.host_bitrate_kbps.load(Ordering::Relaxed), 0);
    assert_eq!(shared.decoded_fps.load(Ordering::Relaxed), 0);
    assert!(!shared.audio_muted.load(Ordering::Relaxed));
    assert_eq!(*shared.active_codec.lock().await, None);
    assert_eq!(shared.video_gate.lock().await.expected_epoch(), None);
    assert_eq!(shared.pli_signal.take(), None);

    // wait_or_disconnect exits immediately when event_tx is closed.
    let (_cmd_tx, mut cmd_rx) = mpsc::channel(4);
    let (ev_tx, ev_rx) = mpsc::channel(4);
    drop(ev_rx);
    assert!(
        wait_or_disconnect(
            Duration::from_secs(60),
            &mut cmd_rx,
            &ev_tx,
            &CancellationToken::new()
        )
        .await
    );
}

#[tokio::test]
async fn uni_stream_epoch_gating_preface_classification_and_control_stale_suppression() {
    use qs_proto::encode_uni_stream_preface;

    // [RX-1] should_replace_reader RFC 1982 epoch gating.
    assert!(should_replace_reader(None, SessionEpoch(1)));
    assert!(should_replace_reader(
        Some(SessionEpoch(5)),
        SessionEpoch(5)
    ));
    assert!(should_replace_reader(
        Some(SessionEpoch(5)),
        SessionEpoch(6)
    ));
    assert!(!should_replace_reader(
        Some(SessionEpoch(5)),
        SessionEpoch(4)
    ));
    assert!(!should_replace_reader(
        Some(SessionEpoch(5)),
        SessionEpoch(5u16.wrapping_add(0x8000))
    ));
    // Wraparound: 0 is newer than u16::MAX.
    assert!(should_replace_reader(
        Some(SessionEpoch(u16::MAX)),
        SessionEpoch(0)
    ));

    // [RX-3] classify_and_forward_uni_stream: EOF, unknown tag, valid 3-byte preface.
    let (tx, mut rx) = mpsc::channel(4);
    let (w_eof, r_eof) = tokio::io::duplex(16);
    drop(w_eof);
    classify_and_forward_uni_stream(r_eof, tx.clone(), CancellationToken::new()).await;
    assert!(rx.try_recv().is_err());

    let (mut w_bad, r_bad) = tokio::io::duplex(16);
    tokio::io::AsyncWriteExt::write_all(&mut w_bad, &[99, 0, 1])
        .await
        .unwrap();
    drop(w_bad);
    classify_and_forward_uni_stream(r_bad, tx.clone(), CancellationToken::new()).await;
    assert!(rx.try_recv().is_err());

    let (mut w_ok, r_ok) = tokio::io::duplex(16);
    let preface = encode_uni_stream_preface(MediaKind::Video, SessionEpoch(42));
    tokio::io::AsyncWriteExt::write_all(&mut w_ok, &preface)
        .await
        .unwrap();
    drop(w_ok);
    classify_and_forward_uni_stream(r_ok, tx, CancellationToken::new()).await;
    let (got_kind, got_epoch, _) = rx.try_recv().unwrap();
    assert_eq!(got_kind, MediaKind::Video);
    assert_eq!(got_epoch, SessionEpoch(42));

    // [RX-2] drain_uni_accept_tasks awaits child task completion.
    let mut classifiers = JoinSet::new();
    let mut reader_tasks = JoinSet::new();
    let mut v_reader = None;
    let mut a_reader = None;
    classifiers.spawn(std::future::pending::<()>());
    reader_tasks.spawn(std::future::pending::<()>());
    drain_uni_accept_tasks(
        &mut classifiers,
        &mut v_reader,
        &mut a_reader,
        &mut reader_tasks,
    )
    .await;
    assert!(classifiers.is_empty());
    assert!(reader_tasks.is_empty());

    // [RX-3] handle_server_control suppresses stale StreamStarted and VideoConfigReady.
    let shared = ConnectionSharedState {
        viewer_count: AtomicU16::new(1),
        host_bitrate_kbps: AtomicU32::new(0),
        decoded_fps: Arc::new(AtomicU16::new(0)),
        audio_muted: AtomicBool::new(false),
        active_codec: Mutex::new(None),
        video_gate: Mutex::new(VideoSessionGate::new()),
        pings: Mutex::new(PingTracker::default()),
        pli_signal: PliSignal::new(),
    };
    let (ev_tx, mut ev_rx) = mpsc::channel(8);
    assert!(
        handle_server_control(
            ServerControl::StreamStarted {
                session_epoch: SessionEpoch(5),
                video_codec: VideoCodec::H264,
                audio: None,
                audio_muted: false,
            },
            1,
            &shared,
            &ev_tx,
        )
        .await
        .is_none()
    );
    while ev_rx.try_recv().is_ok() {}
    assert!(
        handle_server_control(
            ServerControl::StreamStarted {
                session_epoch: SessionEpoch(4),
                video_codec: VideoCodec::Vp9,
                audio: None,
                audio_muted: true,
            },
            1,
            &shared,
            &ev_tx,
        )
        .await
        .is_none()
    );
    assert!(ev_rx.try_recv().is_err());
    assert_eq!(*shared.active_codec.lock().await, Some(VideoCodec::H264));

    assert!(
        handle_server_control(
            ServerControl::VideoConfigReady(VideoConfig {
                codec: VideoCodec::Vp9,
                session_epoch: SessionEpoch(4),
                width: 640,
                height: 360,
                fps: 30,
                codec_string: "vp09.00.10.08".into(),
            }),
            1,
            &shared,
            &ev_tx,
        )
        .await
        .is_none()
    );
    assert!(ev_rx.try_recv().is_err());

    // [UI-2] run_receiver_session fails immediately on empty supported_video without retrying.
    let (empty_ev_tx, mut empty_ev_rx) = mpsc::channel(4);
    let (_cmd_tx, cmd_rx) = mpsc::channel(4);
    let (v_tx, _v_rx) = mpsc::channel(4);
    let (a_tx, _a_rx) = mpsc::channel(4);
    let ep = build_client_endpoint(false).await.unwrap();
    let ticket = SessionTicket::new(ep.addr(), qs_proto::SessionToken::new([1u8; 16]))
        .try_encode()
        .unwrap();
    ep.close().await;
    tokio::time::timeout(
        Duration::from_secs(2),
        run_receiver_session(
            SessionOptions {
                ticket,
                viewer_name: None,
                supported_video: vec![],
                supported_audio: vec![],
                use_relays: false,
            },
            cmd_rx,
            empty_ev_tx,
            MediaChannels {
                video_tx: v_tx,
                audio_tx: a_tx,
            },
            Arc::new(AtomicU16::new(0)),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        empty_ev_rx.try_recv(),
        Ok(ClientEvent::Error(msg)) if msg.contains("No supported video codecs")
    ));
}

proptest! {
    #[test]
    fn media_payload_decode_never_panics(raw in proptest::collection::vec(any::<u8>(), 0..64)) {
        let _ = MediaPayload::decode(&raw);
    }

    #[test]
    fn media_payload_roundtrip_property(
        is_key in any::<bool>(),
        epoch in any::<u16>(),
        pts_us in any::<u64>(),
        payload in proptest::collection::vec(any::<u8>(), 0..32)
    ) {
        let enc = MediaPayload::encode(MediaKind::Video, is_key, SessionEpoch(epoch), pts_us, &payload);
        let (kind, got_key, got_epoch, got_pts, got_data) = MediaPayload::decode(&enc.0).unwrap();
        prop_assert_eq!(kind, MediaKind::Video);
        prop_assert_eq!(got_key, is_key);
        prop_assert_eq!(got_epoch, SessionEpoch(epoch));
        prop_assert_eq!(got_pts, pts_us);
        prop_assert_eq!(got_data, payload.as_slice());

        let enc_a = MediaPayload::encode(MediaKind::Audio, is_key, SessionEpoch(epoch), pts_us, &payload);
        let (ka, got_key_a, got_epoch_a, got_pts_a, got_data_a) = MediaPayload::decode(&enc_a.0).unwrap();
        prop_assert_eq!(ka, MediaKind::Audio);
        prop_assert_eq!(got_key_a, is_key);
        prop_assert_eq!(got_epoch_a, SessionEpoch(epoch));
        prop_assert_eq!(got_pts_a, pts_us);
        prop_assert_eq!(got_data_a, payload.as_slice());
    }
}
