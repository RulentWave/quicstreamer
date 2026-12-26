#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::Arc;
use std::sync::atomic::AtomicU16;
use std::time::Duration;

use bytes::Bytes;
use qs_proto::{AudioCodec, AudioConfig, MediaKind, SessionEpoch, VideoCodec, VideoConfig};
use qs_receiver::{
    ClientEvent, ConnectionCommand, MediaPayload, SessionOptions,
    iroh_client::{MediaChannels, run_receiver_session},
};
use qs_sender::server::{
    BroadcastServer, MediaFrame, ServerLimits, ServerOptions, VIEWER_MEDIA_QUEUE_CAP,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

struct TestViewerGuard {
    cancel: CancellationToken,
    _cmd_tx: mpsc::Sender<ConnectionCommand>,
    task: JoinHandle<()>,
}

impl TestViewerGuard {
    async fn stop(self) {
        self.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
    }
}

fn spawn_test_viewer(
    ticket: String,
    name: &str,
    supported_video: Vec<VideoCodec>,
) -> (
    TestViewerGuard,
    mpsc::Receiver<ClientEvent>,
    mpsc::Receiver<MediaPayload>,
    mpsc::Receiver<MediaPayload>,
) {
    let cancel = CancellationToken::new();
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (event_tx, event_rx) = mpsc::channel(64);
    let (video_tx, video_rx) = mpsc::channel(64);
    let (audio_tx, audio_rx) = mpsc::channel(64);
    let decoded_fps = Arc::new(AtomicU16::new(0));
    let opts = SessionOptions {
        ticket,
        viewer_name: Some(name.into()),
        supported_video,
        supported_audio: vec![AudioCodec::Opus],
        use_relays: false,
    };
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        run_receiver_session(
            opts,
            cmd_rx,
            event_tx,
            MediaChannels { video_tx, audio_tx },
            decoded_fps,
            task_cancel,
        )
        .await;
    });
    (
        TestViewerGuard {
            cancel,
            _cmd_tx: cmd_tx,
            task,
        },
        event_rx,
        video_rx,
        audio_rx,
    )
}

async fn wait_for_event<F>(rx: &mut mpsc::Receiver<ClientEvent>, mut pred: F, label: &str)
where
    F: FnMut(&ClientEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = rx.recv().await {
            if pred(&ev) {
                return;
            }
        }
        panic!("event channel closed before {label}");
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

#[tokio::test]
async fn persistent_ticket_standby_live_mute_standby_live_over_reliable_uni_streams() {
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();
    let ticket = server.ticket.try_encode().unwrap();

    let (viewer, mut ev_rx, mut vid_rx, mut aud_rx) = spawn_test_viewer(
        ticket,
        "LoopbackViewer",
        vec![VideoCodec::H264, VideoCodec::Vp9],
    );

    wait_for_event(
        &mut ev_rx,
        |ev| matches!(ev, ClientEvent::StreamStandby),
        "initial Standby",
    )
    .await;

    let o1 = server
        .enter_live(VideoCodec::H264, 8_000, Some(AudioConfig::default()), false)
        .await;
    assert_eq!(o1.compatible_viewers, 1);
    assert_eq!(o1.rejected_viewers, 0);

    wait_for_event(
        &mut ev_rx,
        |ev| {
            matches!(
                ev,
                ClientEvent::Status {
                    state: "connected",
                    ..
                }
            )
        },
        "Live session 1 connected",
    )
    .await;

    let vcfg1 = VideoConfig {
        codec: VideoCodec::H264,
        session_epoch: o1.session_epoch,
        width: 640,
        height: 360,
        fps: 30,
        codec_string: "avc1.640028".into(),
    };
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::H264.id(),
            session_epoch: o1.session_epoch,
            is_keyframe: true,
            pts_us: 1_000,
            data: Bytes::from_static(b"h264-key-1"),
            video_config: Some(vcfg1),
        })
        .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            session_epoch: o1.session_epoch,
            is_keyframe: true,
            pts_us: 1_000,
            data: Bytes::from_static(b"opus-1"),
            video_config: None,
        })
        .await;

    wait_for_event(
        &mut ev_rx,
        |ev| matches!(ev, ClientEvent::VideoConfig(_)),
        "VideoConfig 1",
    )
    .await;
    let vf1 = tokio::time::timeout(Duration::from_secs(5), vid_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (k, is_key, ep, pts, data) = MediaPayload::decode(&vf1.0).unwrap();
    assert_eq!(k, MediaKind::Video);
    assert!(is_key);
    assert_eq!(ep, o1.session_epoch);
    assert_eq!(pts, 1_000);
    assert_eq!(data, b"h264-key-1");

    let af1 = tokio::time::timeout(Duration::from_secs(5), aud_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (ak, _, aep, _, adata) = MediaPayload::decode(&af1.0).unwrap();
    assert_eq!(ak, MediaKind::Audio);
    assert_eq!(aep, o1.session_epoch);
    assert_eq!(adata, b"opus-1");

    // Soft mute drops audio frames, then unmute resumes (deterministic sentinel test).
    server.set_audio_muted(true).await;
    wait_for_event(
        &mut ev_rx,
        |ev| matches!(ev, ClientEvent::AudioMuteChanged(true)),
        "AudioMuteChanged(true)",
    )
    .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            session_epoch: o1.session_epoch,
            is_keyframe: true,
            pts_us: 2_000,
            data: Bytes::from_static(b"opus-muted"),
            video_config: None,
        })
        .await;
    server.set_audio_muted(false).await;
    wait_for_event(
        &mut ev_rx,
        |ev| matches!(ev, ClientEvent::AudioMuteChanged(false)),
        "AudioMuteChanged(false)",
    )
    .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            session_epoch: o1.session_epoch,
            is_keyframe: true,
            pts_us: 3_000,
            data: Bytes::from_static(b"opus-unmuted-sentinel"),
            video_config: None,
        })
        .await;
    let af_sentinel = tokio::time::timeout(Duration::from_secs(5), aud_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (_, _, _, pts_s, data_s) = MediaPayload::decode(&af_sentinel.0).unwrap();
    assert_eq!(pts_s, 3_000);
    assert_eq!(data_s, b"opus-unmuted-sentinel");

    server.enter_standby().await;
    wait_for_event(
        &mut ev_rx,
        |ev| matches!(ev, ClientEvent::StreamStandby),
        "returned Standby",
    )
    .await;

    let o2 = server.enter_live(VideoCodec::Vp9, 4_000, None, false).await;
    assert!(o2.session_epoch.is_newer_than(o1.session_epoch));
    assert_eq!(o2.compatible_viewers, 1);
    wait_for_event(
        &mut ev_rx,
        |ev| {
            matches!(
                ev,
                ClientEvent::Status {
                    state: "connected",
                    ..
                }
            )
        },
        "Live session 2 connected",
    )
    .await;
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Video,
            codec_id: VideoCodec::Vp9.id(),
            session_epoch: o2.session_epoch,
            is_keyframe: true,
            pts_us: 5_000,
            data: Bytes::from_static(b"vp9-key-2"),
            video_config: Some(VideoConfig {
                codec: VideoCodec::Vp9,
                session_epoch: o2.session_epoch,
                width: 1280,
                height: 720,
                fps: 60,
                codec_string: "vp09.00.41.08".into(),
            }),
        })
        .await;
    let vf2 = tokio::time::timeout(Duration::from_secs(5), vid_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let (_, is_key2, ep2, _, data2) = MediaPayload::decode(&vf2.0).unwrap();
    assert!(is_key2);
    assert_eq!(ep2, o2.session_epoch);
    assert_eq!(data2, b"vp9-key-2");

    viewer.stop().await;
    server.shutdown().await;
}

#[tokio::test]
async fn rejects_incompatible_viewers_both_on_live_join_and_from_standby() {
    let (server, _signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();
    let ticket = server.ticket.try_encode().unwrap();

    let (waiter, mut ev_wait, _, _) =
        spawn_test_viewer(ticket.clone(), "H264OnlyWaiter", vec![VideoCodec::H264]);
    wait_for_event(
        &mut ev_wait,
        |ev| matches!(ev, ClientEvent::StreamStandby),
        "waiter Standby",
    )
    .await;

    let outcome = server.enter_live(VideoCodec::Av1, 6_000, None, false).await;
    assert_eq!(outcome.rejected_viewers, 1);
    assert_eq!(outcome.compatible_viewers, 0);
    wait_for_event(
        &mut ev_wait,
        |ev| matches!(ev, ClientEvent::Error(msg) if msg.contains("AV1")),
        "waiter rejection error",
    )
    .await;

    let (late, mut ev_late, _, _) = spawn_test_viewer(ticket, "Vp9OnlyLate", vec![VideoCodec::Vp9]);
    wait_for_event(
        &mut ev_late,
        |ev| matches!(ev, ClientEvent::Error(msg) if msg.contains("AV1")),
        "late joiner rejection error",
    )
    .await;

    waiter.stop().await;
    late.stop().await;
    server.shutdown().await;
}

#[tokio::test]
async fn slow_viewer_backpressure_does_not_stall_healthy_viewer() {
    let (server, mut signals) = BroadcastServer::start(ServerOptions {
        use_relays: false,
        limits: ServerLimits::default(),
    })
    .await
    .unwrap();
    let ticket = server.ticket.try_encode().unwrap();

    let (fast, mut ev_fast, mut v_fast, mut a_fast) =
        spawn_test_viewer(ticket.clone(), "Fast", vec![VideoCodec::H264]);
    let (slow, mut ev_slow, _v_slow_undrained, _a_slow_undrained) =
        spawn_test_viewer(ticket, "Slow", vec![VideoCodec::H264]);

    wait_for_event(
        &mut ev_fast,
        |e| matches!(e, ClientEvent::StreamStandby),
        "fast standby",
    )
    .await;
    wait_for_event(
        &mut ev_slow,
        |e| matches!(e, ClientEvent::StreamStandby),
        "slow standby",
    )
    .await;

    let outcome = server
        .enter_live(VideoCodec::H264, 8_000, Some(AudioConfig::default()), false)
        .await;
    assert_eq!(outcome.compatible_viewers, 2);
    wait_for_event(
        &mut ev_fast,
        |e| {
            matches!(
                e,
                ClientEvent::Status {
                    state: "connected",
                    ..
                }
            )
        },
        "fast live",
    )
    .await;
    wait_for_event(
        &mut ev_slow,
        |e| {
            matches!(
                e,
                ClientEvent::Status {
                    state: "connected",
                    ..
                }
            )
        },
        "slow live",
    )
    .await;

    let burst = VIEWER_MEDIA_QUEUE_CAP + 40;
    let payload = Bytes::from(vec![0x42u8; 4096]);
    for i in 0..burst {
        server
            .send_frame(MediaFrame {
                kind: MediaKind::Video,
                codec_id: VideoCodec::H264.id(),
                session_epoch: outcome.session_epoch,
                is_keyframe: i == 0 || i == burst - 1,
                pts_us: u64::try_from(i).unwrap().saturating_mul(16_666),
                data: payload.clone(),
                video_config: None,
            })
            .await;
    }
    server
        .send_frame(MediaFrame {
            kind: MediaKind::Audio,
            codec_id: AudioCodec::Opus.id(),
            session_epoch: outcome.session_epoch,
            is_keyframe: true,
            pts_us: 999_000,
            data: Bytes::from_static(b"audio-healthy"),
            video_config: None,
        })
        .await;

    let mut received = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && received < 10 {
        if let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(500), v_fast.recv()).await {
            received += 1;
        }
    }
    assert!(
        received >= 10,
        "healthy viewer stalled (received={received})"
    );
    let af = tokio::time::timeout(Duration::from_secs(3), a_fast.recv())
        .await
        .unwrap()
        .unwrap();
    let (_, _, _, _, adata) = MediaPayload::decode(&af.0).unwrap();
    assert_eq!(adata, b"audio-healthy");

    // Overflow on slow viewer should emit a PLI (best-effort assertion if slow viewer filled its queue).
    assert_eq!(SessionEpoch(1), outcome.session_epoch);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), signals.pli_rx.recv())
            .await
            .is_ok(),
        "expected PLI signal when slow viewer video queue overflows"
    );

    fast.stop().await;
    slow.stop().await;
    server.shutdown().await;
}
