#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use qs_proto::AudioCodec;

use super::*;

#[test]
fn generate_session_token_produces_distinct_verified_tokens() {
    let a = generate_session_token();
    let b = generate_session_token();
    assert!(a.verify(&a));
    assert!(!a.verify(&b));
}

#[test]
fn server_limits_and_options_defaults_are_bounded() {
    let limits = ServerLimits::default();
    assert!(limits.max_pending_handshakes > 0);
    assert!(limits.max_viewers > 0);
    assert!(limits.handshake_timeout >= Duration::from_secs(1));
    assert!(limits.control_write_timeout >= Duration::from_secs(1));
    let opts = ServerOptions::default();
    assert!(opts.use_relays);
}

#[tokio::test]
async fn server_standby_live_standby_transitions_preserve_ticket() {
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();
    let initial_ticket = server.ticket.try_encode().unwrap();
    assert_eq!(server.stream_state().await, ServerStreamState::Standby);

    // [SRV-11] set_audio_muted is a no-op in Standby.
    server.set_audio_muted(true).await;
    assert_eq!(server.stream_state().await, ServerStreamState::Standby);

    // [SRV-4] reserve_epoch allocates monotonically before entering Live.
    let e1 = server.reserve_epoch().await;
    assert_eq!(e1, SessionEpoch(1));
    assert_eq!(server.stream_state().await, ServerStreamState::Standby);

    let o1 = server
        .enter_live_with_epoch(
            e1,
            VideoCodec::H264,
            8_000,
            Some(AudioConfig::default()),
            false,
        )
        .await;
    assert_eq!(o1.session_epoch, SessionEpoch(1));
    assert_eq!(o1.compatible_viewers, 0);
    assert_eq!(o1.rejected_viewers, 0);

    server.set_audio_muted(true).await;
    match server.stream_state().await {
        ServerStreamState::Live(live) => {
            assert_eq!(live.video_codec, VideoCodec::H264);
            assert_eq!(live.bitrate_kbps, 8_000);
            assert!(live.audio_muted);
        }
        ServerStreamState::Standby => panic!("expected Live"),
    }

    // [SRV-7] Connect a real viewer so mismatched codec/epoch drops are verified via sentinel frames.
    let client_ep = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut send_ctrl, mut recv_ctrl) = conn.open_bi().await.unwrap();
    write_control_msg(
        &mut send_ctrl,
        &ClientControl::Hello {
            session_token: server.ticket.session_token,
            viewer_name: Some("Sentinel".into()),
            supported_video: vec![VideoCodec::H264, VideoCodec::Vp9],
            supported_audio: vec![AudioCodec::Opus],
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_control_msg::<_, ServerControl>(&mut recv_ctrl)
            .await
            .unwrap(),
        ServerControl::Welcome { .. }
    ));

    let vcfg = VideoConfig {
        codec: VideoCodec::H264,
        session_epoch: e1,
        width: 640,
        height: 360,
        fps: 30,
        codec_string: "avc1.640028".into(),
    };
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Vp9.id(),
            session_epoch: e1,
            is_keyframe: true,
            pts_us: 1,
            data: Bytes::from_static(b"wrong-codec"),
            video_config: Some(vcfg.clone()),
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: 99,
            session_epoch: e1,
            is_keyframe: true,
            pts_us: 2,
            data: Bytes::from_static(b"wrong-audio"),
            video_config: None,
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            session_epoch: SessionEpoch(99),
            is_keyframe: true,
            pts_us: 3,
            data: Bytes::from_static(b"stale-epoch"),
            video_config: None,
        })
        .await;
    // Wrong-codec frame must NOT mutate stored video_config.
    match server.stream_state().await {
        ServerStreamState::Live(live) => assert_eq!(live.video_config, None),
        ServerStreamState::Standby => panic!("expected Live"),
    }
    // Send valid unmuted audio + video sentinel and verify viewer receives ONLY the sentinels.
    server.set_audio_muted(false).await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            session_epoch: e1,
            is_keyframe: true,
            pts_us: 10,
            data: Bytes::from_static(b"sentinel-video"),
            video_config: Some(vcfg),
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            session_epoch: e1,
            is_keyframe: false,
            pts_us: 11,
            data: Bytes::from_static(b"sentinel-audio"),
            video_config: None,
        })
        .await;
    let mut got_video = false;
    let mut got_audio = false;
    for _ in 0..2 {
        let mut uni = tokio::time::timeout(Duration::from_secs(3), conn.accept_uni())
            .await
            .unwrap()
            .unwrap();
        let mut preface = [0u8; qs_proto::UNI_STREAM_PREFACE_LEN];
        tokio::io::AsyncReadExt::read_exact(&mut uni, &mut preface)
            .await
            .unwrap();
        let (kind, epoch) = qs_proto::decode_uni_stream_preface(&preface).unwrap();
        assert_eq!(epoch, e1);
        let frame = qs_proto::read_media_frame(&mut uni).await.unwrap();
        match kind {
            MediaKind::Video => {
                assert_eq!(&frame.payload[..], b"sentinel-video");
                got_video = true;
            }
            MediaKind::Audio => {
                assert_eq!(&frame.payload[..], b"sentinel-audio");
                got_audio = true;
            }
        }
    }
    assert!(got_video && got_audio);
    client_ep.close().await;

    server.enter_standby().await;
    assert_eq!(server.stream_state().await, ServerStreamState::Standby);
    assert_eq!(server.ticket.try_encode().unwrap(), initial_ticket);

    // Second Live session advances SessionEpoch monotonically on the same ticket.
    let o2 = server.enter_live(VideoCodec::Vp9, 4_000, None, false).await;
    assert_eq!(o2.session_epoch, SessionEpoch(2));

    server.shutdown().await;
}

#[tokio::test]
async fn request_keyframe_eligibility_matrix_and_ping_rate_limit() {
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();
    let now = Instant::now();

    // Standby + missing viewer -> false.
    assert!(
        !server
            .shared
            .state
            .lock()
            .await
            .request_keyframe_if_eligible(1, now)
    );

    // Live + missing viewer -> false.
    let _ = server
        .enter_live(VideoCodec::H264, 4_000, None, false)
        .await;
    assert!(
        !server
            .shared
            .state
            .lock()
            .await
            .request_keyframe_if_eligible(1, now)
    );

    // Connect a real loopback viewer to test registered + Live eligibility and Ping rate limit.
    let client_ep = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut send_ctrl, mut recv_ctrl) = conn.open_bi().await.unwrap();
    write_control_msg(
        &mut send_ctrl,
        &ClientControl::Hello {
            session_token: server.ticket.session_token,
            viewer_name: Some("Tester".into()),
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![],
        },
    )
    .await
    .unwrap();
    let welcome: ServerControl = read_control_msg(&mut recv_ctrl).await.unwrap();
    let viewer_id = match welcome {
        ServerControl::Welcome { viewer_id, .. } => viewer_id,
        other => panic!("expected Welcome, got {other:?}"),
    };

    // Wait briefly until viewer is active in state map.
    assert_eq!(server.viewer_count().await, 1);

    // Registered + Live -> true, then throttled.
    assert!(
        server
            .shared
            .state
            .lock()
            .await
            .request_keyframe_if_eligible(viewer_id, now)
    );
    assert!(
        !server
            .shared
            .state
            .lock()
            .await
            .request_keyframe_if_eligible(viewer_id, now + Duration::from_millis(10))
    );

    // Ping rate limiter allows first ping, blocks rapid repeat, allows after interval.
    assert!(
        server
            .shared
            .state
            .lock()
            .await
            .record_ping_and_should_pong(viewer_id, now)
    );
    assert!(
        !server
            .shared
            .state
            .lock()
            .await
            .record_ping_and_should_pong(viewer_id, now + Duration::from_millis(10))
    );
    assert!(
        server
            .shared
            .state
            .lock()
            .await
            .record_ping_and_should_pong(viewer_id, now + PING_MIN_INTERVAL)
    );

    // Standby + registered -> false.
    server.enter_standby().await;
    assert!(
        !server
            .shared
            .state
            .lock()
            .await
            .request_keyframe_if_eligible(viewer_id, now + Duration::from_secs(5))
    );

    drop(send_ctrl);
    drop(recv_ctrl);
    client_ep.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn rejects_invalid_token_non_hello_and_max_viewers() {
    let limits = ServerLimits {
        max_viewers: 1,
        ..ServerLimits::default()
    };
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits,
    })
    .await
    .unwrap();
    let client_ep = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();

    // 1. Wrong session token -> Rejected.
    let c1 = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut s1, mut r1) = c1.open_bi().await.unwrap();
    write_control_msg(
        &mut s1,
        &ClientControl::Hello {
            session_token: SessionToken::new([0xFF; 16]),
            viewer_name: None,
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![],
        },
    )
    .await
    .unwrap();
    let resp1: ServerControl = read_control_msg(&mut r1).await.unwrap();
    assert!(matches!(resp1, ServerControl::Rejected { ref reason } if reason.contains("token")));

    // 2. Non-Hello first message -> Rejected.
    let c2 = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut s2, mut r2) = c2.open_bi().await.unwrap();
    write_control_msg(
        &mut s2,
        &ClientControl::Ping {
            nonce: 1,
            client_time_us: 1,
        },
    )
    .await
    .unwrap();
    let resp2: ServerControl = read_control_msg(&mut r2).await.unwrap();
    assert!(matches!(resp2, ServerControl::Rejected { ref reason } if reason.contains("Hello")));

    // 3. First valid viewer fills max_viewers = 1; second valid viewer is Rejected.
    let c3 = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut s3, mut r3) = c3.open_bi().await.unwrap();
    write_control_msg(
        &mut s3,
        &ClientControl::Hello {
            session_token: server.ticket.session_token,
            viewer_name: Some("One".into()),
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![],
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_control_msg::<_, ServerControl>(&mut r3).await.unwrap(),
        ServerControl::Welcome { .. }
    ));

    let c4 = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut s4, mut r4) = c4.open_bi().await.unwrap();
    write_control_msg(
        &mut s4,
        &ClientControl::Hello {
            session_token: server.ticket.session_token,
            viewer_name: Some("Two".into()),
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![],
        },
    )
    .await
    .unwrap();
    let resp4: ServerControl = read_control_msg(&mut r4).await.unwrap();
    assert!(matches!(resp4, ServerControl::Rejected { ref reason } if reason.contains("maximum")));

    client_ep.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn lifecycle_queue_saturation_disconnects_viewer_instead_of_dropping_state() {
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();
    let client_ep = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut send_ctrl, mut recv_ctrl) = conn.open_bi().await.unwrap();
    write_control_msg(
        &mut send_ctrl,
        &ClientControl::Hello {
            session_token: server.ticket.session_token,
            viewer_name: Some("Stalled".into()),
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![],
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_control_msg::<_, ServerControl>(&mut recv_ctrl)
            .await
            .unwrap(),
        ServerControl::Welcome { .. }
    ));

    // Saturate the viewer's lifecycle queue directly and verify broadcast_lifecycle disconnects it.
    {
        let mut st = server.shared.state.lock().await;
        let v = st.viewers.values().next().unwrap();
        for _ in 0..LIFECYCLE_QUEUE_CAP {
            assert_eq!(
                v.ctrl
                    .send_lifecycle(LifecycleMsg::StreamStandby { viewer_count: 1 }),
                LifecycleSendResult::Sent
            );
        }
        st.broadcast_lifecycle(&LifecycleMsg::AudioMuteChanged { muted: true });
        assert!(st.viewers.is_empty());
    }

    client_ep.close().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn standby_viewer_receives_rejected_deterministically_even_when_lifecycle_queue_full() {
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();
    let client_ep = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut send_ctrl, mut recv_ctrl) = conn.open_bi().await.unwrap();
    write_control_msg(
        &mut send_ctrl,
        &ClientControl::Hello {
            session_token: server.ticket.session_token,
            viewer_name: Some("H264Only".into()),
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![],
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_control_msg::<_, ServerControl>(&mut recv_ctrl)
            .await
            .unwrap(),
        ServerControl::Welcome { .. }
    ));

    // Fill lifecycle queue completely; dedicated reject_tx must still deliver Rejected on current_thread.
    {
        let st = server.shared.state.lock().await;
        let v = st.viewers.values().next().unwrap();
        for _ in 0..LIFECYCLE_QUEUE_CAP {
            assert_eq!(
                v.ctrl
                    .send_lifecycle(LifecycleMsg::StreamStandby { viewer_count: 1 }),
                LifecycleSendResult::Sent
            );
        }
    }

    let outcome = server.enter_live(VideoCodec::Av1, 4_000, None, false).await;
    assert_eq!(outcome.rejected_viewers, 1);
    assert_eq!(server.viewer_count().await, 0);

    let mut saw_rejected = false;
    for _ in 0..=LIFECYCLE_QUEUE_CAP {
        let msg: ServerControl =
            tokio::time::timeout(Duration::from_secs(3), read_control_msg(&mut recv_ctrl))
                .await
                .unwrap()
                .unwrap();
        if matches!(msg, ServerControl::Rejected { ref reason } if reason.contains("AV1")) {
            saw_rejected = true;
            break;
        }
    }
    assert!(saw_rejected, "expected terminal ServerControl::Rejected");

    client_ep.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn stalled_control_write_evicts_viewer_on_timeout() {
    let limits = ServerLimits {
        control_write_timeout: Duration::from_millis(120),
        ..ServerLimits::default()
    };
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits,
    })
    .await
    .unwrap();
    let client_ep = iroh::Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let conn = client_ep
        .connect(server.ticket.addr.clone(), ALPN)
        .await
        .unwrap();
    let (mut send_ctrl, mut recv_ctrl) = conn.open_bi().await.unwrap();
    write_control_msg(
        &mut send_ctrl,
        &ClientControl::Hello {
            session_token: server.ticket.session_token,
            viewer_name: Some("StalledWriter".into()),
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![],
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_control_msg::<_, ServerControl>(&mut recv_ctrl)
            .await
            .unwrap(),
        ServerControl::Welcome { .. }
    ));

    // Drop recv_ctrl without closing conn so host writes fail/time out promptly.
    drop(recv_ctrl);
    tokio::time::sleep(Duration::from_millis(40)).await;
    server
        .enter_live(VideoCodec::H264, 4_000, None, false)
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && server.viewer_count().await > 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(server.viewer_count().await, 0);

    client_ep.close().await;
    server.shutdown().await;
}
