use std::time::Duration;

use bytes::Bytes;
use qs_proto::{
    ALPN, AbrConfig, AudioCodec, AudioConfig, ClientControl, MediaKind, ServerControl,
    SessionTicket, SessionToken, VideoCodec, VideoConfig, read_control_msg, write_control_msg,
};
use qs_receiver::{
    ClientEvent, ConnectionCommand, MediaPayload, SessionOptions,
    iroh_client::{self, MediaChannels, build_client_endpoint},
};
use qs_sender::server::{BroadcastServer, MediaFrame, ServerLimits};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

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

    // Keep-active rollback (`restore_running_codec`) preserves running generation so frames flow.
    server
        .restore_running_codec(VideoCodec::Av1, cs1.generation)
        .await;
    let (_, _, cs_rb) = server.status_summary().await;
    assert_eq!(cs_rb, cs1);
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Av1.id(),
            codec_generation: cs1.generation,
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
