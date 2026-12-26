use std::time::Duration;

use bytes::Bytes;
use qs_proto::{
    ALPN, AbrConfig, AudioCodec, AudioConfig, BitrateMode, ClientControl, CodecAvailability,
    KeyframeReason, MediaKind, ServerControl, SessionTicket, SessionToken, VideoCodec, VideoConfig,
    read_control_msg, write_control_msg,
};
use qs_receiver::{
    ClientEvent, ConnectionCommand, MediaPayload, SessionOptions,
    iroh_client::{self, MediaChannels, build_client_endpoint},
};
use qs_sender::server::{
    BroadcastServer, CodecChangeOutcome, CodecState, MediaFrame, RollbackOutcome, ServerLimits,
    ServerOptions,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};

async fn wait_for_codec(
    rx: &mut watch::Receiver<CodecState>,
    expected: VideoCodec,
    timeout: Duration,
) -> CodecState {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let cur = *rx.borrow_and_update();
        if cur.codec == expected {
            return cur;
        }
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remain.is_zero(),
            "timed out waiting for codec {expected:?}, got {:?}",
            cur.codec
        );
        tokio::time::timeout(remain, rx.changed())
            .await
            .expect("timed out waiting for codec transition")
            .expect("codec_rx closed");
    }
}

struct TestViewer {
    cmd_tx: mpsc::Sender<ConnectionCommand>,
    event_rx: mpsc::Receiver<ClientEvent>,
    video_rx: mpsc::Receiver<MediaPayload>,
    audio_rx: mpsc::Receiver<MediaPayload>,
    task: tokio::task::JoinHandle<()>,
}

async fn connect_test_viewer(ticket: &str, name: &str, video_caps: Vec<VideoCodec>) -> TestViewer {
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (event_tx, event_rx) = mpsc::channel(64);
    let (video_tx, video_rx) = mpsc::channel(16);
    let (audio_tx, audio_rx) = mpsc::channel(16);
    let opts = SessionOptions {
        ticket: ticket.into(),
        viewer_name: Some(name.into()),
        supported_video: video_caps,
        supported_audio: vec![AudioCodec::Opus],
        use_relays: false,
    };
    let channels = MediaChannels { video_tx, audio_tx };
    let task = tokio::spawn(iroh_client::run_receiver_session(
        opts, cmd_rx, event_tx, channels,
    ));
    TestViewer {
        cmd_tx,
        event_rx,
        video_rx,
        audio_rx,
        task,
    }
}

async fn wait_connected(v: &mut TestViewer) {
    for _ in 0..20 {
        match tokio::time::timeout(Duration::from_secs(3), v.event_rx.recv()).await {
            Ok(Some(ClientEvent::Status {
                state: "connected", ..
            })) => return,
            Ok(Some(_)) => continue,
            other => panic!("expected connected status, got {other:?}"),
        }
    }
    panic!("viewer did not reach connected state");
}

async fn wait_video_config<F>(v: &mut TestViewer, timeout: Duration, mut pred: F) -> VideoConfig
where
    F: FnMut(&VideoConfig) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remain.is_zero(), "timed out waiting for VideoConfig");
        match tokio::time::timeout(remain, v.event_rx.recv()).await {
            Ok(Some(ClientEvent::VideoConfig(cfg))) if pred(&cfg) => return cfg,
            Ok(Some(_)) => continue,
            other => panic!("unexpected event while waiting for VideoConfig: {other:?}"),
        }
    }
}

async fn wait_audio_config<F>(
    v: &mut TestViewer,
    timeout: Duration,
    mut pred: F,
) -> Option<AudioConfig>
where
    F: FnMut(&Option<AudioConfig>) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remain.is_zero(), "timed out waiting for AudioConfig");
        match tokio::time::timeout(remain, v.event_rx.recv()).await {
            Ok(Some(ClientEvent::AudioConfig(cfg))) if pred(&cfg) => return cfg,
            Ok(Some(_)) => continue,
            other => panic!("unexpected event while waiting for AudioConfig: {other:?}"),
        }
    }
}

async fn wait_stats_matching<F>(v: &mut TestViewer, timeout: Duration, mut pred: F)
where
    F: FnMut(u32, Option<VideoCodec>) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remain.is_zero(), "timed out waiting for matching Stats");
        match tokio::time::timeout(remain, v.event_rx.recv()).await {
            Ok(Some(ClientEvent::Stats {
                host_bitrate_kbps,
                active_codec,
                ..
            })) if pred(host_bitrate_kbps, active_codec) => return,
            Ok(Some(_)) => continue,
            other => panic!("unexpected event while waiting for Stats: {other:?}"),
        }
    }
}

async fn wait_video_frame_matching(
    rx: &mut mpsc::Receiver<MediaPayload>,
    target_pts: u64,
    optional_pts: Option<u64>,
    timeout: Duration,
) -> (bool, u64, usize) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remain.is_zero(),
            "timed out waiting for video frame pts_us={target_pts}"
        );
        let MediaPayload(buf) = tokio::time::timeout(remain, rx.recv())
            .await
            .expect("timed out waiting for video payload")
            .expect("video_rx closed");
        let (kind, is_key, pts_us, data) = MediaPayload::decode(&buf).unwrap();
        assert_eq!(kind, MediaKind::Video);
        if pts_us == target_pts {
            return (is_key, pts_us, data.len());
        }
        assert_eq!(
            Some(pts_us),
            optional_pts,
            "unexpected out-of-order/stale video frame pts_us={pts_us} while waiting for {target_pts}"
        );
    }
}

async fn wait_pli_cooldown(last_pli: &mut Option<tokio::time::Instant>) {
    // Respect both client PLI_THROTTLE (250ms) and server PliThrottler (350ms).
    const COOLDOWN: Duration = Duration::from_millis(380);
    if let Some(prev) = *last_pli {
        let elapsed = tokio::time::Instant::now().saturating_duration_since(prev);
        if elapsed < COOLDOWN {
            tokio::time::sleep(COOLDOWN - elapsed).await;
        }
    }
    *last_pli = Some(tokio::time::Instant::now());
}

#[tokio::test]
async fn iroh_loopback_streams_video_audio_pli_stats_and_shuts_down_cleanly() {
    let (server, mut signals) = BroadcastServer::start(
        false,
        VideoCodec::Av1,
        None,
        AbrConfig::default(),
        Some(AudioConfig::default()),
    )
    .await
    .expect("start BroadcastServer");

    let ticket_str = server.ticket.encode();
    let mut v = connect_test_viewer(
        &ticket_str,
        "Loopback",
        vec![VideoCodec::Av1, VideoCodec::H264],
    )
    .await;
    wait_connected(&mut v).await;

    tokio::time::timeout(Duration::from_secs(3), signals.pli_rx.recv())
        .await
        .expect("timed out waiting for initial PLI")
        .expect("pli channel closed");

    let (_, _, cs) = server.status_summary().await;
    let video_bytes = vec![0x42u8; 5_000];
    let vcfg = VideoConfig {
        codec: VideoCodec::Av1,
        width: 1280,
        height: 720,
        fps: 60,
        codec_string: "av01.0.08M.08".into(),
    };
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Av1.id(),
            codec_generation: cs.generation,
            is_keyframe: true,
            pts_us: 12_345,
            data: Bytes::from(video_bytes.clone()),
            video_config: Some(vcfg.clone()),
        })
        .await;

    let audio_bytes = vec![0x77u8; 160];
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            codec_generation: 0,
            is_keyframe: true,
            pts_us: 20_000,
            data: Bytes::from(audio_bytes.clone()),
            video_config: None,
        })
        .await;

    let MediaPayload(vbuf) = tokio::time::timeout(Duration::from_secs(3), v.video_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (vkind, vkey, vpts, vdata) = MediaPayload::decode(&vbuf).unwrap();
    assert_eq!(vkind, MediaKind::Video);
    assert!(vkey);
    assert_eq!(vpts, 12_345);
    assert_eq!(vdata, video_bytes.as_slice());

    let MediaPayload(abuf) = tokio::time::timeout(Duration::from_secs(3), v.audio_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (akind, _, apts, adata) = MediaPayload::decode(&abuf).unwrap();
    assert_eq!(akind, MediaKind::Audio);
    assert_eq!(apts, 20_000);
    assert_eq!(adata, audio_bytes.as_slice());

    // Dynamically disable audio and confirm viewer receives AudioConfig(None).
    server.set_audio_config(None).await;

    let mut got_vcfg = false;
    let mut got_stats = false;
    let mut got_audio_off = false;
    for _ in 0..30 {
        match tokio::time::timeout(Duration::from_secs(3), v.event_rx.recv()).await {
            Ok(Some(ClientEvent::VideoConfig(c))) => {
                assert_eq!(c, vcfg);
                got_vcfg = true;
            }
            Ok(Some(ClientEvent::AudioConfig(None))) => {
                got_audio_off = true;
            }
            Ok(Some(ClientEvent::Stats {
                active_codec, path, ..
            })) => {
                assert_eq!(active_codec, Some(VideoCodec::Av1));
                assert!(
                    path.is_direct(),
                    "expected direct loopback path, got {path:?}"
                );
                got_stats = true;
            }
            Ok(Some(_)) => continue,
            other => panic!("unexpected event: {other:?}"),
        }
        if got_vcfg && got_stats && got_audio_off {
            break;
        }
    }
    assert!(got_vcfg && got_stats && got_audio_off);

    let snap = server.status_snapshot().await;
    assert_eq!(snap.viewers.len(), 1);
    assert!(snap.viewers[0].path.is_direct());
    assert_eq!(server.viewer_paths().await, snap.viewers);

    let _ = v.cmd_tx.send(ConnectionCommand::Disconnect).await;
    tokio::time::timeout(Duration::from_secs(3), v.task)
        .await
        .expect("viewer task timed out")
        .expect("viewer task panicked");
    server.shutdown().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), signals.pli_rx.recv())
            .await
            .expect("pli_rx should close on shutdown")
            .is_none()
    );
}

#[tokio::test]
async fn rejects_bad_token_non_hello_and_cleans_up_aborted_welcome() {
    let (server, _signals) =
        BroadcastServer::start(false, VideoCodec::Av1, None, AbrConfig::default(), None)
            .await
            .unwrap();
    let ticket = server.ticket.clone();
    let client_ep = build_client_endpoint(false).await.unwrap();

    // 1. Bad session token -> Rejected.
    {
        let conn = client_ep.connect(ticket.addr.clone(), ALPN).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write_control_msg(
            &mut tx,
            &ClientControl::Hello {
                session_token: SessionToken::new([0xFF; 16]),
                viewer_name: Some("Mallory".into()),
                supported_video: vec![VideoCodec::H264],
                supported_audio: vec![],
            },
        )
        .await
        .unwrap();
        let resp: ServerControl = read_control_msg(&mut rx).await.unwrap();
        assert!(matches!(resp, ServerControl::Rejected { .. }));
    }

    // 2. Non-Hello first message -> Rejected.
    {
        let conn = client_ep.connect(ticket.addr.clone(), ALPN).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write_control_msg(
            &mut tx,
            &ClientControl::Ping {
                nonce: 1,
                client_time_us: 0,
            },
        )
        .await
        .unwrap();
        let resp: ServerControl = read_control_msg(&mut rx).await.unwrap();
        assert!(matches!(resp, ServerControl::Rejected { .. }));
    }

    // 3. Valid Hello immediately dropped before reading Welcome must not leak viewer.
    {
        let conn = client_ep.connect(ticket.addr.clone(), ALPN).await.unwrap();
        let (mut tx, rx) = conn.open_bi().await.unwrap();
        write_control_msg(
            &mut tx,
            &ClientControl::Hello {
                session_token: ticket.session_token,
                viewer_name: Some("Flaky".into()),
                supported_video: vec![VideoCodec::H264],
                supported_audio: vec![],
            },
        )
        .await
        .unwrap();
        drop(rx);
        drop(tx);
        conn.close(0u32.into(), b"bye");
    }

    tokio::time::sleep(Duration::from_millis(200)).await;
    let (count, _, cs) = server.status_summary().await;
    assert_eq!(count, 0);
    assert_eq!(cs.codec, VideoCodec::Av1);

    client_ep.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn multi_viewer_codec_negotiation_stale_gen_rollback_and_viewer_cap() {
    let limits = ServerLimits {
        max_viewers: 2,
        ..ServerLimits::default()
    };
    let (server, mut signals) = BroadcastServer::start_with_limits(
        false,
        VideoCodec::Av1,
        None,
        AbrConfig::default(),
        None,
        limits,
    )
    .await
    .unwrap();
    let ticket_str = server.ticket.encode();
    assert_eq!(SessionTicket::decode(&ticket_str).unwrap().version, 1);

    assert!(server.viewer_paths().await.is_empty());

    // Viewer 1 supports AV1 + H.264 -> stays AV1.
    let mut v1 =
        connect_test_viewer(&ticket_str, "V1", vec![VideoCodec::Av1, VideoCodec::H264]).await;
    wait_connected(&mut v1).await;
    let (cnt1, _, cs1) = server.status_summary().await;
    assert_eq!(cnt1, 1);
    assert_eq!(cs1.codec, VideoCodec::Av1);

    // Viewer 2 is H.264-only -> triggers downgrade to H.264 and advances generation.
    let mut v2 = connect_test_viewer(&ticket_str, "V2", vec![VideoCodec::H264]).await;
    wait_connected(&mut v2).await;
    tokio::time::timeout(Duration::from_secs(2), signals.codec_rx.changed())
        .await
        .unwrap()
        .unwrap();
    let (cnt2, _, cs2) = server.status_summary().await;
    assert_eq!(cnt2, 2);
    assert_eq!(cs2.codec, VideoCodec::H264);
    assert!(cs2.generation > cs1.generation);
    let vp2 = server.viewer_paths().await;
    assert_eq!(vp2.len(), 2);
    assert!(vp2[0].id < vp2[1].id);
    assert!(vp2.iter().all(|v| v.path.is_direct()));

    // Stale AV1 frame from old generation must NOT overwrite active_codec or reach viewers.
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Av1.id(),
            codec_generation: cs1.generation,
            is_keyframe: true,
            pts_us: 1,
            data: Bytes::from_static(&[1, 2, 3]),
            video_config: Some(VideoConfig {
                codec: VideoCodec::Av1,
                width: 1280,
                height: 720,
                fps: 60,
                codec_string: "av01.0.08M.08".into(),
            }),
        })
        .await;
    let (_, _, cs_after_stale) = server.status_summary().await;
    assert_eq!(cs_after_stale, cs2);
    assert!(
        tokio::time::timeout(Duration::from_millis(120), v1.video_rx.recv())
            .await
            .is_err(),
        "stale-generation frame must not be forwarded to v1"
    );

    // Viewer 3 exceeds max_viewers = 2 -> Rejected.
    let mut v3 = connect_test_viewer(&ticket_str, "V3", vec![VideoCodec::H264]).await;
    let mut rejected = false;
    for _ in 0..10 {
        if let Ok(Some(ClientEvent::Error(msg))) =
            tokio::time::timeout(Duration::from_secs(2), v3.event_rx.recv()).await
            && msg.contains("limit")
        {
            rejected = true;
            break;
        }
    }
    assert!(rejected);

    // Monotonic keep-active rollback (`restore_running_codec`) advances generation (never rewinds -> no ABA).
    let cs_rb = server
        .restore_running_codec(VideoCodec::Av1, cs2.generation)
        .await
        .expect("matching expected_gen should restore running codec monotonically");
    assert_eq!(cs_rb.codec, VideoCodec::Av1);
    assert!(cs_rb.generation > cs2.generation);
    // Mismatched expected_gen must NOT clobber current state.
    assert!(
        server
            .restore_running_codec(VideoCodec::H264, 999)
            .await
            .is_none()
    );
    // Delayed rollback targeting old generation cs2 must be Superseded (no ABA collision).
    assert!(matches!(
        server.rollback_codec_if_current(cs2.generation, None).await,
        RollbackOutcome::Superseded(cur) if cur == cs_rb
    ));
    let (_, _, cs_after) = server.status_summary().await;
    assert_eq!(cs_after, cs_rb);
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Av1.id(),
            codec_generation: cs_rb.generation,
            is_keyframe: true,
            pts_us: 55_555,
            data: Bytes::from_static(&[9, 8, 7]),
            video_config: Some(VideoConfig {
                codec: VideoCodec::Av1,
                width: 640,
                height: 360,
                fps: 60,
                codec_string: "av01.0.08M.08".into(),
            }),
        })
        .await;
    let MediaPayload(rb_buf) = tokio::time::timeout(Duration::from_secs(2), v1.video_rx.recv())
        .await
        .expect("rolled-back running codec frames must flow")
        .unwrap();
    let (_, _, rb_pts, rb_data) = MediaPayload::decode(&rb_buf).unwrap();
    assert_eq!(rb_pts, 55_555);
    assert_eq!(rb_data, &[9, 8, 7]);

    let _ = v1.cmd_tx.send(ConnectionCommand::Disconnect).await;
    let _ = v2.cmd_tx.send(ConnectionCommand::Disconnect).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), v1.task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), v2.task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), v3.task).await;
    server.shutdown().await;
}

#[tokio::test]
async fn split_control_frame_survives_concurrent_writer_ticks() {
    let (server, _signals) = BroadcastServer::start(
        false,
        VideoCodec::Av1,
        None,
        AbrConfig::default(),
        Some(AudioConfig::default()),
    )
    .await
    .unwrap();
    let ticket = server.ticket.clone();
    let client_ep = build_client_endpoint(false).await.unwrap();
    let conn = client_ep.connect(ticket.addr.clone(), ALPN).await.unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();

    write_control_msg(
        &mut tx,
        &ClientControl::Hello {
            session_token: ticket.session_token,
            viewer_name: Some("SplitFrame".into()),
            supported_video: vec![VideoCodec::H264],
            supported_audio: vec![AudioCodec::Opus],
        },
    )
    .await
    .unwrap();
    let welcome: ServerControl = read_control_msg(&mut rx).await.unwrap();
    assert!(matches!(welcome, ServerControl::Welcome { .. }));

    // Encode a Ping frame using the exact wire format ([u32 BE len][payload]).
    let mut framed = Vec::new();
    let ping = ClientControl::Ping {
        nonce: 0x1234_5678,
        client_time_us: 99_999,
    };
    write_control_msg(&mut framed, &ping).await.unwrap();
    assert!(framed.len() > 2);

    // Send only the first 2 bytes of the length prefix and flush.
    tx.write_all(&framed[..2]).await.unwrap();
    tx.flush().await.unwrap();

    // Trigger a writer event (AudioConfigChanged) and wait until both AudioConfigChanged
    // and at least one periodic HostStats frame arrive while reader is suspended mid-frame.
    server.set_audio_config(None).await;
    let mut got_audio = false;
    let mut got_stats = false;
    for _ in 0..10 {
        let msg: ServerControl =
            tokio::time::timeout(Duration::from_secs(3), read_control_msg(&mut rx))
                .await
                .expect("timed out waiting for writer tick during split frame")
                .unwrap();
        match msg {
            ServerControl::AudioConfigChanged(None) => got_audio = true,
            ServerControl::HostStats { .. } => got_stats = true,
            _ => {}
        }
        if got_audio && got_stats {
            break;
        }
    }
    assert!(got_audio && got_stats);

    // Now send the remainder of the Ping frame and verify the server decodes it intact.
    tx.write_all(&framed[2..]).await.unwrap();
    tx.flush().await.unwrap();

    let mut got_pong = false;
    for _ in 0..10 {
        let msg: ServerControl =
            tokio::time::timeout(Duration::from_secs(3), read_control_msg(&mut rx))
                .await
                .expect("timed out waiting for Pong after split frame")
                .unwrap();
        if matches!(
            msg,
            ServerControl::Pong {
                nonce: 0x1234_5678,
                client_time_us: 99_999,
                ..
            }
        ) {
            got_pong = true;
            break;
        }
    }
    assert!(
        got_pong,
        "server must reply with matching Pong after split frame"
    );

    conn.close(0u32.into(), b"done");
    client_ep.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn four_codec_auto_downgrade_upgrade_reject_unavailable_and_bitrate_modes() {
    let (server, mut signals) = BroadcastServer::start_with_options(ServerOptions {
        use_relays: false,
        preferred_codec: VideoCodec::Av1,
        host_supported_codecs: vec![
            VideoCodec::Av1,
            VideoCodec::H265,
            VideoCodec::H264,
            VideoCodec::Vp9,
        ],
        abr_config: AbrConfig::new(1_500, 12_000, 6_000).unwrap(),
        bitrate_mode: BitrateMode::Abr,
        fixed_bitrate_kbps: 6_000,
        active_audio: None,
        limits: ServerLimits::default(),
        force_codec: None,
    })
    .await
    .unwrap();
    let ticket_str = server.ticket.encode();

    // Viewer 1 supports all 4 codecs -> stays AV1.
    let mut v1 = connect_test_viewer(
        &ticket_str,
        "AllCodecs",
        vec![
            VideoCodec::Av1,
            VideoCodec::H265,
            VideoCodec::H264,
            VideoCodec::Vp9,
        ],
    )
    .await;
    wait_connected(&mut v1).await;
    assert_eq!(server.status_summary().await.2.codec, VideoCodec::Av1);

    // Viewer 2 supports only H.265/H.264/VP9 -> auto-downgrades to H.265.
    let mut v2 = connect_test_viewer(
        &ticket_str,
        "NoAv1",
        vec![VideoCodec::H265, VideoCodec::H264, VideoCodec::Vp9],
    )
    .await;
    wait_connected(&mut v2).await;
    tokio::time::timeout(Duration::from_secs(2), signals.codec_rx.changed())
        .await
        .unwrap()
        .unwrap();
    let cs_h265 = server.status_summary().await.2;
    assert_eq!(cs_h265.codec, VideoCodec::H265);

    // bump_video_generation publishes monotonically onto codec_tx (never stays stale behind server).
    let bumped = server.bump_video_generation().await;
    assert!(bumped.generation > cs_h265.generation);
    assert_eq!(signals.codec_rx.borrow().generation, bumped.generation);

    // Attempting to select AV1 while v2 is connected must be rejected.
    assert_eq!(
        server.set_preferred_codec(VideoCodec::Av1).await,
        Err(CodecAvailability::ViewerUnsupported {
            supported: 1,
            total: 2
        })
    );

    // Viewer 3 supports only H.264/VP9 -> H.264; viewer 4 supports only VP9 -> VP9.
    let mut v3 = connect_test_viewer(
        &ticket_str,
        "H264Vp9",
        vec![VideoCodec::H264, VideoCodec::Vp9],
    )
    .await;
    wait_connected(&mut v3).await;
    assert_eq!(server.status_summary().await.2.codec, VideoCodec::H264);

    // Stale rollback_codec_if_current must NOT clobber newer viewer downgrade,
    // and DOES revert `preferred_codec` if it still matched the failed codec.
    let forced_h265 = server.force_codec_state(VideoCodec::H265).await;
    assert!(forced_h265.generation > bumped.generation);
    let rb_stale = server
        .rollback_codec_if_current(bumped.generation, Some((VideoCodec::Av1, VideoCodec::H265)))
        .await;
    assert!(matches!(rb_stale, RollbackOutcome::Superseded(cs) if cs.codec == VideoCodec::H265));
    let snap_after_sup = server.status_snapshot().await;
    assert_eq!(snap_after_sup.preferred_codec, VideoCodec::H265);
    assert_eq!(snap_after_sup.codec_state.codec, VideoCodec::H265);
    // Matching rollback_codec_if_current reverts both preferred and active codec.
    let rb_cur = server
        .rollback_codec_if_current(
            forced_h265.generation,
            Some((VideoCodec::H265, VideoCodec::Av1)),
        )
        .await;
    assert!(matches!(rb_cur, RollbackOutcome::RolledBack(cs) if cs.codec == VideoCodec::H264));
    assert_eq!(
        server.status_snapshot().await.preferred_codec,
        VideoCodec::Av1
    );

    let mut v4 = connect_test_viewer(&ticket_str, "Vp9Only", vec![VideoCodec::Vp9]).await;
    wait_connected(&mut v4).await;
    assert_eq!(server.status_summary().await.2.codec, VideoCodec::Vp9);

    // Disconnecting incompatible viewers auto-upgrades back to preferred AV1 (wait on codec_rx).
    for v in [v2, v3, v4] {
        let _ = v.cmd_tx.send(ConnectionCommand::Disconnect).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), v.task).await;
    }
    wait_for_codec(
        &mut signals.codec_rx,
        VideoCodec::Av1,
        Duration::from_secs(3),
    )
    .await;

    // Invalid ABR bounds must return Err.
    assert!(server.set_abr_bounds(10_000, 2_000).await.is_err());

    // Fixed bitrate mode & ABR bounds controls return monotonic BitrateState.
    let b1 = server.set_fixed_bitrate(20_000).await;
    assert_eq!(b1.kbps, 20_000);
    let snap_fixed = server.status_snapshot().await;
    assert_eq!(snap_fixed.bitrate_mode, BitrateMode::Fixed);
    assert_eq!(snap_fixed.bitrate_kbps, 20_000);
    assert_eq!(
        server.set_abr_bounds(2_000, 10_000).await.unwrap().kbps,
        20_000
    );
    let b2 = server.set_bitrate_mode(BitrateMode::Abr).await;
    assert_eq!(b2.kbps, 10_000);
    assert!(b2.generation > b1.generation);
    let snap_abr = server.status_snapshot().await;
    assert_eq!(snap_abr.bitrate_mode, BitrateMode::Abr);
    assert_eq!(snap_abr.bitrate_kbps, 10_000);
    assert_eq!(snap_abr.abr_config.min_kbps, 2_000);
    assert_eq!(snap_abr.abr_config.max_kbps, 10_000);

    // Selecting VP9 manually works when all viewers support it.
    let res = server.set_preferred_codec(VideoCodec::Vp9).await.unwrap();
    assert!(matches!(
        res,
        CodecChangeOutcome::Switched(cs) if cs.codec == VideoCodec::Vp9
    ));
    assert_eq!(server.status_summary().await.2.codec, VideoCodec::Vp9);

    let _ = v1.cmd_tx.send(ConnectionCommand::Disconnect).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), v1.task).await;
    server.shutdown().await;

    // Verify NoHostEncoder rejection and PinnedByForceCodec outcome.
    let (pinned_srv, _psig) = BroadcastServer::start_with_options(ServerOptions {
        use_relays: false,
        preferred_codec: VideoCodec::H264,
        force_codec: Some(VideoCodec::H264),
        host_supported_codecs: vec![VideoCodec::H264],
        ..ServerOptions::default()
    })
    .await
    .unwrap();
    assert_eq!(
        pinned_srv.set_preferred_codec(VideoCodec::Av1).await,
        Ok(CodecChangeOutcome::PinnedByForceCodec(VideoCodec::H264))
    );
    pinned_srv.shutdown().await;

    let (limited_srv, _lsig) = BroadcastServer::start_with_options(ServerOptions {
        use_relays: false,
        preferred_codec: VideoCodec::H264,
        host_supported_codecs: vec![VideoCodec::H264],
        ..ServerOptions::default()
    })
    .await
    .unwrap();
    assert_eq!(
        limited_srv.set_preferred_codec(VideoCodec::Av1).await,
        Err(CodecAvailability::NoHostEncoder)
    );
    limited_srv.shutdown().await;
}

#[tokio::test]
async fn midstream_resolution_fps_codec_bitrate_and_audio_transitions_over_iroh() {
    let (server, mut signals) = BroadcastServer::start_with_options(ServerOptions {
        use_relays: false,
        preferred_codec: VideoCodec::H264,
        force_codec: None,
        host_supported_codecs: vec![VideoCodec::Av1, VideoCodec::H264, VideoCodec::Vp9],
        abr_config: AbrConfig::new(1_500, 12_000, 6_000).unwrap(),
        bitrate_mode: BitrateMode::Abr,
        fixed_bitrate_kbps: 6_000,
        active_audio: Some(AudioConfig::default()),
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();

    let ticket_str = server.ticket.encode();
    let mut v = connect_test_viewer(
        &ticket_str,
        "MidstreamIroh",
        vec![VideoCodec::Av1, VideoCodec::H264, VideoCodec::Vp9],
    )
    .await;
    wait_connected(&mut v).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), signals.pli_rx.recv())
        .await
        .expect("timed out waiting for initial PLI");
    let mut last_pli = Some(tokio::time::Instant::now());

    // 1. Initial H.264 stream (1280x720 @ 60) + Opus audio.
    let cs0 = server.status_summary().await.2;
    assert_eq!(cs0.codec, VideoCodec::H264);
    let cfg0 = VideoConfig {
        codec: VideoCodec::H264,
        width: 1280,
        height: 720,
        fps: 60,
        codec_string: "avc1.640028".into(),
    };
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            codec_generation: cs0.generation,
            is_keyframe: true,
            pts_us: 1_000,
            data: Bytes::from(vec![0x11u8; 2_000]),
            video_config: Some(cfg0.clone()),
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            codec_generation: cs0.generation,
            is_keyframe: false,
            pts_us: 17_666,
            data: Bytes::from(vec![0x12u8; 800]),
            video_config: None,
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            codec_generation: 0,
            is_keyframe: true,
            pts_us: 20_000,
            data: Bytes::from(vec![0xA1u8; 120]),
            video_config: None,
        })
        .await;

    assert_eq!(
        wait_video_config(&mut v, Duration::from_secs(3), |c| c == &cfg0).await,
        cfg0
    );
    let MediaPayload(p0k) = tokio::time::timeout(Duration::from_secs(3), v.video_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(MediaPayload::decode(&p0k).unwrap().1);
    let MediaPayload(p0d) = tokio::time::timeout(Duration::from_secs(3), v.video_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!MediaPayload::decode(&p0d).unwrap().1);
    let MediaPayload(a0) = tokio::time::timeout(Duration::from_secs(3), v.audio_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(MediaPayload::decode(&a0).unwrap().0, MediaKind::Audio);

    // 2. Midstream resolution + FPS change via bump_video_generation().
    let cs_res = server.bump_video_generation().await;
    assert!(cs_res.generation > cs0.generation);
    // Stale frame from old generation must be dropped.
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            codec_generation: cs0.generation,
            is_keyframe: true,
            pts_us: 99_999,
            data: Bytes::from(vec![0xEEu8; 500]),
            video_config: Some(cfg0),
        })
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(120), v.video_rx.recv())
            .await
            .is_err(),
        "stale-generation frame must not reach viewer"
    );

    let cfg_res = VideoConfig {
        codec: VideoCodec::H264,
        width: 640,
        height: 360,
        fps: 30,
        codec_string: "avc1.42e01f".into(),
    };
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            codec_generation: cs_res.generation,
            is_keyframe: true,
            pts_us: 33_333,
            data: Bytes::from(vec![0x21u8; 1_500]),
            video_config: Some(cfg_res.clone()),
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            codec_generation: cs_res.generation,
            is_keyframe: false,
            pts_us: 66_666,
            data: Bytes::from(vec![0x22u8; 600]),
            video_config: None,
        })
        .await;
    assert_eq!(
        wait_video_config(&mut v, Duration::from_secs(3), |c| c == &cfg_res).await,
        cfg_res
    );
    let MediaPayload(p1k) = tokio::time::timeout(Duration::from_secs(3), v.video_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(MediaPayload::decode(&p1k).unwrap().2, 33_333);
    let MediaPayload(p1d) = tokio::time::timeout(Duration::from_secs(3), v.video_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(MediaPayload::decode(&p1d).unwrap().2, 66_666);

    // 3. Midstream FPS-only change via bump_video_generation().
    let cs_fps = server.bump_video_generation().await;
    assert!(cs_fps.generation > cs_res.generation);
    let cfg_fps = VideoConfig {
        fps: 120,
        ..cfg_res.clone()
    };
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            codec_generation: cs_fps.generation,
            is_keyframe: true,
            pts_us: 100_000,
            data: Bytes::from(vec![0x31u8; 1_200]),
            video_config: Some(cfg_fps.clone()),
        })
        .await;
    assert_eq!(
        wait_video_config(&mut v, Duration::from_secs(3), |c| c.fps == 120).await,
        cfg_fps
    );
    let MediaPayload(p2k) = tokio::time::timeout(Duration::from_secs(3), v.video_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(MediaPayload::decode(&p2k).unwrap().2, 100_000);

    // 4. Midstream bitrate mode, fixed target, and ABR bounds.
    let br_fixed = server.set_fixed_bitrate(9_500).await;
    assert_eq!(br_fixed.kbps, 9_500);
    assert_eq!(signals.bitrate_rx.borrow().kbps, 9_500);
    wait_stats_matching(&mut v, Duration::from_secs(3), |br, _| br == 9_500).await;

    let br_bounds_while_fixed = server.set_abr_bounds(2_000, 5_000).await.unwrap();
    assert_eq!(br_bounds_while_fixed.kbps, 9_500);
    let br_abr = server.set_bitrate_mode(BitrateMode::Abr).await;
    assert_eq!(br_abr.kbps, 5_000);
    wait_stats_matching(&mut v, Duration::from_secs(3), |br, _| br == 5_000).await;

    // 5. Midstream codec switches: H.264 -> VP9 -> AV1.
    let cs_vp9 = match server.set_preferred_codec(VideoCodec::Vp9).await.unwrap() {
        CodecChangeOutcome::Switched(cs) => cs,
        other => panic!("expected Switched(Vp9), got {other:?}"),
    };
    assert_eq!(cs_vp9.codec, VideoCodec::Vp9);
    // Stale H.264 frame must be dropped.
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            codec_generation: cs_fps.generation,
            is_keyframe: true,
            pts_us: 110_000,
            data: Bytes::from(vec![0xFFu8; 500]),
            video_config: Some(cfg_fps),
        })
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(120), v.video_rx.recv())
            .await
            .is_err(),
        "stale H.264 frame after VP9 switch must be dropped"
    );

    let cfg_vp9 = VideoConfig {
        codec: VideoCodec::Vp9,
        width: 640,
        height: 360,
        fps: 120,
        codec_string: VideoCodec::Vp9.default_codec_string().into(),
    };
    // First VP9 keyframe advertises VideoConfigChanged(Vp9); unreliable datagrams may
    // race ahead of the reliable control stream and be dropped by the H.264 filter, or
    // arrive right after VideoConfigChanged updates expected_codec_id.
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Vp9.id(),
            codec_generation: cs_vp9.generation,
            is_keyframe: true,
            pts_us: 120_000,
            data: Bytes::from(vec![0x41u8; 1_400]),
            video_config: Some(cfg_vp9.clone()),
        })
        .await;
    assert_eq!(
        wait_video_config(&mut v, Duration::from_secs(3), |c| {
            c.codec == VideoCodec::Vp9
        })
        .await,
        cfg_vp9
    );
    // Exercise receiver-initiated PLI recovery (respecting 350ms server PliThrottler).
    wait_pli_cooldown(&mut last_pli).await;
    v.cmd_tx
        .send(ConnectionCommand::RequestKeyframe(
            KeyframeReason::DecoderReset,
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), signals.pli_rx.recv())
        .await
        .expect("timed out waiting for VP9 recovery PLI")
        .expect("pli_rx closed");

    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Vp9.id(),
            codec_generation: cs_vp9.generation,
            is_keyframe: true,
            pts_us: 124_000,
            data: Bytes::from(vec![0x41u8; 1_400]),
            video_config: Some(cfg_vp9.clone()),
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Vp9.id(),
            codec_generation: cs_vp9.generation,
            is_keyframe: false,
            pts_us: 128_333,
            data: Bytes::from(vec![0x42u8; 400]),
            video_config: None,
        })
        .await;
    let (k3, _, _) = wait_video_frame_matching(
        &mut v.video_rx,
        124_000,
        Some(120_000),
        Duration::from_secs(3),
    )
    .await;
    assert!(k3);
    let (d3, _, _) =
        wait_video_frame_matching(&mut v.video_rx, 128_333, None, Duration::from_secs(3)).await;
    assert!(!d3);

    let cs_av1 = match server.set_preferred_codec(VideoCodec::Av1).await.unwrap() {
        CodecChangeOutcome::Switched(cs) => cs,
        other => panic!("expected Switched(Av1), got {other:?}"),
    };
    assert_eq!(cs_av1.codec, VideoCodec::Av1);
    let cfg_av1 = VideoConfig {
        codec: VideoCodec::Av1,
        width: 640,
        height: 360,
        fps: 120,
        codec_string: VideoCodec::Av1.default_codec_string().into(),
    };
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Av1.id(),
            codec_generation: cs_av1.generation,
            is_keyframe: true,
            pts_us: 150_000,
            data: Bytes::from(vec![0x51u8; 1_600]),
            video_config: Some(cfg_av1.clone()),
        })
        .await;
    assert_eq!(
        wait_video_config(&mut v, Duration::from_secs(3), |c| {
            c.codec == VideoCodec::Av1
        })
        .await,
        cfg_av1
    );
    wait_pli_cooldown(&mut last_pli).await;
    v.cmd_tx
        .send(ConnectionCommand::RequestKeyframe(
            KeyframeReason::DecoderReset,
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), signals.pli_rx.recv())
        .await
        .expect("timed out waiting for AV1 recovery PLI")
        .expect("pli_rx closed");
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Av1.id(),
            codec_generation: cs_av1.generation,
            is_keyframe: true,
            pts_us: 154_000,
            data: Bytes::from(vec![0x51u8; 1_600]),
            video_config: Some(cfg_av1.clone()),
        })
        .await;
    let (k4, _, _) = wait_video_frame_matching(
        &mut v.video_rx,
        154_000,
        Some(150_000),
        Duration::from_secs(3),
    )
    .await;
    assert!(k4);

    // 6. Midstream audio disable -> re-enable with updated frame_ms.
    server.set_audio_config(None).await;
    assert_eq!(
        wait_audio_config(&mut v, Duration::from_secs(3), |c| c.is_none()).await,
        None
    );
    let new_acfg = AudioConfig {
        frame_ms: 10,
        ..AudioConfig::default()
    };
    server.set_audio_config(Some(new_acfg.clone())).await;
    assert_eq!(
        wait_audio_config(&mut v, Duration::from_secs(3), |c| {
            c.as_ref().is_some_and(|a| a.frame_ms == 10)
        })
        .await,
        Some(new_acfg)
    );
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            codec_generation: 0,
            is_keyframe: true,
            pts_us: 200_000,
            data: Bytes::from(vec![0xA2u8; 96]),
            video_config: None,
        })
        .await;
    let MediaPayload(a1) = tokio::time::timeout(Duration::from_secs(3), v.audio_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(MediaPayload::decode(&a1).unwrap().2, 200_000);

    let _ = v.cmd_tx.send(ConnectionCommand::Disconnect).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), v.task).await;
    server.shutdown().await;
}
