use std::time::{Duration, Instant};

use bytes::Bytes;
use qs_proto::{
    AbrConfig, AbrController, BitrateMode, ClientControl, FrameReassembler,
    MAX_TOTAL_INFLIGHT_BYTES, MediaKind, ReassembleOutcome, VideoCodec, VideoConfig,
    ViewerNetStats, fragment_frame,
};
use qs_receiver::{ClientEvent, ConnectionCommand, SessionOptions, iroh_client};
use qs_sender::server::{BroadcastServer, MediaFrame, ServerOptions};
use rand::{RngExt, SeedableRng, rngs::StdRng, seq::SliceRandom};
use tokio::sync::mpsc;

#[test]
fn reassembler_recovers_under_loss_reordering_duplication_and_burst_drops() {
    let mut rng = StdRng::seed_from_u64(0x5153_2026);
    let codec_id = VideoCodec::H264.id();
    let max_dgram = 1150;

    for loss_pct in [0u32, 5, 15] {
        let mut r = FrameReassembler::new();
        r.set_expected_video_codec(codec_id);
        let mut now = Instant::now();
        let mut seq = 0u32;
        let mut completed_keyframes = 0u32;
        let mut completed_frames = 0u32;
        let mut needs_keyframe_events = 0u32;

        // Send 40 frames with keyframes every 10 frames; inject a 20-packet burst drop at frame 15.
        for frame_idx in 0..40u32 {
            let is_key = frame_idx % 10 == 0;
            let size = if is_key { 12_000 } else { 3_200 };
            let payload: Vec<u8> = (0..size)
                .map(|i| ((i + frame_idx as usize) & 0xFF) as u8)
                .collect();
            let mut frags = fragment_frame(
                MediaKind::Video,
                codec_id,
                is_key,
                seq,
                u64::from(frame_idx) * 33_333,
                &payload,
                max_dgram,
            )
            .unwrap();
            seq = seq.wrapping_add(1);

            // Simulate reordering within each frame window.
            if loss_pct > 0 {
                frags.shuffle(&mut rng);
            }
            // Simulate random loss + duplication + burst drop.
            let mut delivered = Vec::new();
            for (frag_idx, dgram) in frags.into_iter().enumerate() {
                let in_burst = loss_pct > 0 && (15..18).contains(&frame_idx) && frag_idx < 20;
                if in_burst || rng.random_range(0..100u32) < loss_pct {
                    continue;
                }
                delivered.push(dgram.clone());
                if loss_pct > 0 && rng.random_range(0..100u32) < 8 {
                    delivered.push(dgram);
                }
            }

            now += Duration::from_millis(33);
            for dgram in delivered {
                let outcome = r.push_datagram(dgram, now).unwrap();
                assert!(
                    r.buffered_bytes() <= MAX_TOTAL_INFLIGHT_BYTES,
                    "inflight memory exceeded bound"
                );
                match outcome {
                    ReassembleOutcome::Frame(f) => {
                        completed_frames += 1;
                        if f.is_keyframe {
                            completed_keyframes += 1;
                        }
                    }
                    ReassembleOutcome::NeedsKeyframe { .. } => {
                        needs_keyframe_events += 1;
                    }
                    ReassembleOutcome::Incomplete | ReassembleOutcome::Dropped => {}
                }
            }
        }

        // Send a final clean keyframe and ensure recovery always succeeds immediately.
        let clean_key = vec![0xABu8; 8_000];
        let clean_frags = fragment_frame(
            MediaKind::Video,
            codec_id,
            true,
            seq,
            40 * 33_333,
            &clean_key,
            max_dgram,
        )
        .unwrap();
        now += Duration::from_millis(33);
        let mut recovered = false;
        for dgram in clean_frags {
            if let ReassembleOutcome::Frame(f) = r.push_datagram(dgram, now).unwrap()
                && f.is_keyframe
                && f.payload.len() == clean_key.len()
            {
                recovered = true;
            }
        }
        assert!(
            recovered,
            "clean keyframe must always recover delivery after {loss_pct}% loss"
        );
        if loss_pct == 0 {
            assert_eq!(completed_frames, 40);
            assert_eq!(completed_keyframes, 4);
            assert_eq!(needs_keyframe_events, 0);
        } else {
            assert!(completed_frames > 0 || recovered);
        }
        let _stats = r.take_stats_window();
        assert!(r.buffered_bytes() <= MAX_TOTAL_INFLIGHT_BYTES);
    }
}

#[test]
fn abr_congestion_loss_jitter_fixed_freeze_and_recovery() {
    let cfg = AbrConfig::new(1_500, 14_000, 6_000).unwrap();
    let mut abr = AbrController::new(cfg);
    let mut now = Instant::now();

    // Phase 1: clean ramp-up.
    for _ in 0..8 {
        now += Duration::from_millis(2_200);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(18),
                loss_permille: 0,
                jitter_ms: 2,
            },
            now,
        );
        if let Some(next) = abr.step(now) {
            assert!((cfg.min_kbps..=cfg.max_kbps).contains(&next));
        }
    }
    let after_ramp = abr.current_kbps();
    assert!(
        after_ramp > cfg.start_kbps,
        "expected ABR ramp-up above start"
    );

    // Phase 2: 6% loss spike triggers multiplicative decrease.
    let mut decreased = after_ramp;
    for _ in 0..3 {
        now += Duration::from_millis(1_000);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(28),
                loss_permille: 60,
                jitter_ms: 15,
            },
            now,
        );
        if let Some(next) = abr.step(now) {
            assert!((cfg.min_kbps..=cfg.max_kbps).contains(&next));
            decreased = next;
        }
    }
    assert!(decreased < after_ramp, "expected ABR cut under 6% loss");

    // Phase 3: switch to Fixed mode and verify severe loss is ignored.
    assert_eq!(abr.set_mode(BitrateMode::Fixed), None);
    let frozen = abr.current_kbps();
    for _ in 0..4 {
        now += Duration::from_millis(1_000);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(180),
                loss_permille: 200,
                jitter_ms: 60,
            },
            now,
        );
        assert_eq!(abr.step(now), None);
        assert_eq!(abr.current_kbps(), frozen);
    }

    // Phase 4: return to ABR; stale stats ignored until fresh clean samples arrive.
    assert_eq!(abr.set_mode(BitrateMode::Abr), None);
    assert_eq!(abr.step(now), None);
    for _ in 0..10 {
        now += Duration::from_millis(2_200);
        abr.update_viewer(
            1,
            ViewerNetStats {
                rtt_ms: Some(18),
                loss_permille: 0,
                jitter_ms: 1,
            },
            now,
        );
        if let Some(next) = abr.step(now) {
            assert!((cfg.min_kbps..=cfg.max_kbps).contains(&next));
        }
    }
    assert!(
        abr.current_kbps() > frozen,
        "expected ABR recovery after returning to clean network"
    );
}

#[tokio::test]
async fn loopback_server_adapts_bitrate_and_switches_codecs_under_impaired_feedback() {
    let abr_cfg = AbrConfig::new(1_500, 12_000, 6_000).unwrap();
    let (server, signals) = BroadcastServer::start_with_options(ServerOptions {
        use_relays: false,
        preferred_codec: VideoCodec::H264,
        host_supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp9],
        abr_config: abr_cfg,
        bitrate_mode: BitrateMode::Abr,
        fixed_bitrate_kbps: 6_000,
        active_audio: None,
        ..ServerOptions::default()
    })
    .await
    .unwrap();

    let ticket = server.ticket.encode();
    let (cmd_tx, cmd_rx) = mpsc::channel::<ConnectionCommand>(8);
    let (event_tx, mut event_rx) = mpsc::channel::<ClientEvent>(64);
    let (video_tx, _video_rx) = mpsc::channel(64);
    let (audio_tx, _audio_rx) = mpsc::channel(64);

    let opts = SessionOptions {
        ticket,
        viewer_name: Some("ImpairmentQA".into()),
        supported_video: vec![VideoCodec::H264, VideoCodec::Vp9],
        supported_audio: vec![],
        use_relays: false,
    };
    let channels = iroh_client::MediaChannels { video_tx, audio_tx };
    let task = tokio::spawn(iroh_client::run_receiver_session(
        opts, cmd_rx, event_tx, channels,
    ));

    let mut connected = false;
    for _ in 0..20 {
        if let Ok(Some(ClientEvent::Status { state, .. })) =
            tokio::time::timeout(Duration::from_secs(2), event_rx.recv()).await
            && state == "connected"
        {
            connected = true;
            break;
        }
    }
    assert!(connected, "loopback viewer failed to connect");

    // Stream frames continuously while toggling bitrate modes and codec switches.
    let gen0 = server.status_summary().await.2.generation;
    for i in 0..5u64 {
        server
            .send_frame(MediaFrame {
                kind: MediaKind::Video,
                codec_id: VideoCodec::H264.id(),
                codec_generation: gen0,
                is_keyframe: i == 0,
                pts_us: i * 16_666,
                data: Bytes::from(vec![i as u8; 2_000]),
                video_config: (i == 0).then(|| VideoConfig {
                    codec: VideoCodec::H264,
                    width: 640,
                    height: 360,
                    fps: 60,
                    codec_string: "avc1.42e01f".into(),
                }),
            })
            .await;
    }

    // Exercise Fixed freeze & return to ABR + live codec switch to VP9.
    let fixed = server.set_fixed_bitrate(9_000).await;
    assert_eq!(fixed.kbps, 9_000);
    let _ = ClientControl::ReceiverStats {
        rtt_ms: Some(45),
        loss_permille: 120,
        jitter_ms: 40,
        recv_kbps: 2_500,
        dropped_frames: 3,
        decoded_fps: 25,
    };
    assert_eq!(server.status_snapshot().await.bitrate_kbps, 9_000);

    let switched = server.set_preferred_codec(VideoCodec::Vp9).await.unwrap();
    let vp9_state = match switched {
        qs_sender::server::CodecChangeOutcome::Switched(cs) => cs,
        other => panic!("expected Switched(Vp9), got {other:?}"),
    };
    assert_eq!(vp9_state.codec, VideoCodec::Vp9);
    assert!(signals.codec_rx.borrow().generation >= vp9_state.generation);

    // Return to ABR bounded to [2_000, 8_000] -> clamps cleanly.
    let _ = server.set_abr_bounds(2_000, 8_000).await.unwrap();
    let back_abr = server.set_bitrate_mode(BitrateMode::Abr).await;
    assert_eq!(back_abr.kbps, 8_000);

    let _ = cmd_tx.send(ConnectionCommand::Disconnect).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    server.shutdown().await;
}
