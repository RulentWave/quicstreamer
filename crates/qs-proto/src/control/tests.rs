#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use proptest::prelude::*;

use super::*;

/// Placeholder 16-byte session token used across control-plane tests.
const TEST_TOKEN_BYTES: [u8; 16] = [9u8; 16];

fn valid_video_config() -> VideoConfig {
    VideoConfig {
        codec: VideoCodec::Av1,
        session_epoch: SessionEpoch(3),
        width: 1920,
        height: 1080,
        fps: 60,
        codec_string: "av01.0.08M.08".into(),
    }
}

#[tokio::test]
async fn control_msg_roundtrip_client_and_server_variants() {
    let (mut client, mut server) = tokio::io::duplex(4096);
    let hello = ClientControl::Hello {
        session_token: SessionToken::new(TEST_TOKEN_BYTES),
        viewer_name: Some("Alice".into()),
        supported_video: vec![VideoCodec::Av1, VideoCodec::H264],
        supported_audio: vec![AudioCodec::Opus],
    };
    write_control_msg(&mut client, &hello).await.unwrap();
    let got: ClientControl = read_control_msg(&mut server).await.unwrap();
    match got {
        ClientControl::Hello {
            session_token,
            viewer_name,
            supported_video,
            supported_audio,
        } => {
            assert!(session_token.verify(&SessionToken::new(TEST_TOKEN_BYTES)));
            assert_eq!(viewer_name.as_deref(), Some("Alice"));
            assert_eq!(supported_video, vec![VideoCodec::Av1, VideoCodec::H264]);
            assert_eq!(supported_audio, vec![AudioCodec::Opus]);
        }
        ClientControl::RequestKeyframe { .. }
        | ClientControl::ReceiverStats { .. }
        | ClientControl::Ping { .. } => panic!("unexpected variant"),
    }

    let welcome = ServerControl::Welcome {
        viewer_id: 7,
        state: StreamWelcome::Live {
            session_epoch: SessionEpoch(3),
            video_codec: VideoCodec::Av1,
            video_config: Some(valid_video_config()),
            audio: Some(AudioConfig::default()),
            audio_muted: true,
        },
        viewer_count: 2,
    };
    write_control_msg(&mut server, &welcome).await.unwrap();
    let got_welcome: ServerControl = read_control_msg(&mut client).await.unwrap();
    assert_eq!(got_welcome, welcome);
}

#[tokio::test]
async fn rejects_oversized_zero_trailing_and_invalid_control_msgs() {
    // Zero length.
    let (mut c, mut s) = tokio::io::duplex(64);
    c.write_all(&0u32.to_be_bytes()).await.unwrap();
    assert_eq!(
        read_control_msg::<_, ServerControl>(&mut s)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    // Oversized length.
    let (mut c, mut s) = tokio::io::duplex(64);
    let oversized = u32::try_from(MAX_CONTROL_MSG_BYTES + 1).unwrap();
    c.write_all(&oversized.to_be_bytes()).await.unwrap();
    assert_eq!(
        read_control_msg::<_, ServerControl>(&mut s)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    // Trailing garbage byte.
    let (mut c, mut s) = tokio::io::duplex(128);
    let mut raw = postcard::to_allocvec(&ClientControl::Ping {
        nonce: 1,
        client_time_us: 2,
    })
    .unwrap();
    raw.push(0xAA);
    let raw_len = u32::try_from(raw.len()).unwrap();
    c.write_all(&raw_len.to_be_bytes()).await.unwrap();
    c.write_all(&raw).await.unwrap();
    assert_eq!(
        read_control_msg::<_, ClientControl>(&mut s)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );

    // Exact MAX_CONTROL_MSG_BYTES accepted by length guard; write accepts == MAX and rejects MAX + 1.
    assert_eq!(MAX_CONTROL_MSG_BYTES, 64 * 1024);
    let exact_reason_len = MAX_CONTROL_MSG_BYTES - 4; // 1-byte variant tag + 3-byte varint len
    let exact_msg = ServerControl::Rejected {
        reason: "x".repeat(exact_reason_len),
    };
    assert_eq!(
        postcard::to_allocvec(&exact_msg).unwrap().len(),
        MAX_CONTROL_MSG_BYTES
    );
    let mut exact_buf = Vec::new();
    write_control_msg(&mut exact_buf, &exact_msg).await.unwrap();
    assert_eq!(exact_buf.len(), 4 + MAX_CONTROL_MSG_BYTES);

    let mut too_big_buf = Vec::new();
    let too_big_msg = ServerControl::Rejected {
        reason: "x".repeat(MAX_CONTROL_MSG_BYTES),
    };
    assert_eq!(
        write_control_msg(&mut too_big_buf, &too_big_msg)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let (mut c, mut s) = tokio::io::duplex(MAX_CONTROL_MSG_BYTES + 16);
    let exact_len = u32::try_from(MAX_CONTROL_MSG_BYTES).unwrap();
    let payload = vec![0xFFu8; MAX_CONTROL_MSG_BYTES];
    c.write_all(&exact_len.to_be_bytes()).await.unwrap();
    c.write_all(&payload).await.unwrap();
    let exact_err = read_control_msg::<_, ClientControl>(&mut s)
        .await
        .unwrap_err();
    // Must fail postcard decoding, NOT length-limit rejection.
    assert_eq!(exact_err.kind(), io::ErrorKind::InvalidData);
    assert!(
        !exact_err
            .to_string()
            .contains("invalid control message length")
    );
}

#[test]
fn validate_control_boundary_checks() {
    // loss_permille exact boundary 1000 valid, 1001 invalid.
    let stats_ok = ClientControl::ReceiverStats {
        rtt_ms: Some(10),
        loss_permille: 1000,
        jitter_ms: 0,
        recv_kbps: 0,
        dropped_frames: 0,
        decoded_fps: 60,
    };
    assert!(stats_ok.validate().is_ok());

    let stats_bad = ClientControl::ReceiverStats {
        rtt_ms: Some(10),
        loss_permille: 1001,
        jitter_ms: 0,
        recv_kbps: 0,
        dropped_frames: 0,
        decoded_fps: 60,
    };
    assert_eq!(
        stats_bad.validate(),
        Err(ControlValidationError::InvalidLossPermille(1001))
    );

    // viewer_name boundary.
    let name_ok = ClientControl::Hello {
        session_token: SessionToken::new([1u8; 16]),
        viewer_name: Some("x".repeat(MAX_VIEWER_NAME_CHARS)),
        supported_video: vec![VideoCodec::Av1],
        supported_audio: vec![],
    };
    assert!(name_ok.validate().is_ok());
    let name_too_long = ClientControl::Hello {
        session_token: SessionToken::new([1u8; 16]),
        viewer_name: Some("x".repeat(MAX_VIEWER_NAME_CHARS + 1)),
        supported_video: vec![VideoCodec::Av1],
        supported_audio: vec![],
    };
    assert_eq!(
        name_too_long.validate(),
        Err(ControlValidationError::InvalidViewerName)
    );

    // Empty / too-long codec lists.
    let empty_video = ClientControl::Hello {
        session_token: SessionToken::new([1u8; 16]),
        viewer_name: None,
        supported_video: vec![],
        supported_audio: vec![],
    };
    assert_eq!(
        empty_video.validate(),
        Err(ControlValidationError::InvalidCodecList)
    );
    let too_many_audio = ClientControl::Hello {
        session_token: SessionToken::new([1u8; 16]),
        viewer_name: None,
        supported_video: vec![VideoCodec::H264],
        supported_audio: vec![AudioCodec::Opus; MAX_CODEC_LIST_LEN + 1],
    };
    assert_eq!(
        too_many_audio.validate(),
        Err(ControlValidationError::InvalidCodecList)
    );

    // VideoConfig / AudioConfig / Rejected bounds.
    let mut bad_w = valid_video_config();
    bad_w.width = 0;
    assert_eq!(
        ServerControl::VideoConfigReady(bad_w).validate(),
        Err(ControlValidationError::InvalidVideoConfig("dimensions"))
    );

    let mut bad_fps = valid_video_config();
    bad_fps.fps = 0;
    assert_eq!(
        ServerControl::VideoConfigReady(bad_fps).validate(),
        Err(ControlValidationError::InvalidVideoConfig("fps"))
    );

    let mut bad_cs = valid_video_config();
    bad_cs.codec_string.clear();
    assert_eq!(
        ServerControl::VideoConfigReady(bad_cs).validate(),
        Err(ControlValidationError::InvalidVideoConfig("codec_string"))
    );

    let bad_audio = AudioConfig {
        sample_rate: 0,
        ..AudioConfig::default()
    };
    assert_eq!(
        ServerControl::StreamStarted {
            session_epoch: SessionEpoch(1),
            video_codec: VideoCodec::H264,
            audio: Some(bad_audio),
            audio_muted: false,
        }
        .validate(),
        Err(ControlValidationError::InvalidAudioConfig("sample_rate"))
    );

    assert_eq!(
        ServerControl::Rejected {
            reason: "r".repeat(MAX_REJECT_REASON_BYTES + 1),
        }
        .validate(),
        Err(ControlValidationError::ReasonTooLong)
    );
    assert!(
        ServerControl::Rejected {
            reason: "r".repeat(MAX_REJECT_REASON_BYTES),
        }
        .validate()
        .is_ok()
    );
    assert!(
        ServerControl::Welcome {
            viewer_id: 1,
            state: StreamWelcome::Standby,
            viewer_count: 1,
        }
        .validate()
        .is_ok()
    );

    // [PROTO-8] Independent subpattern and boundary checks.
    let mut bad_h = valid_video_config();
    bad_h.height = 0;
    assert_eq!(
        ServerControl::VideoConfigReady(bad_h).validate(),
        Err(ControlValidationError::InvalidVideoConfig("dimensions"))
    );
    let mut exact_cs = valid_video_config();
    exact_cs.codec_string = "a".repeat(MAX_CODEC_STRING_BYTES);
    assert!(ServerControl::VideoConfigReady(exact_cs).validate().is_ok());
    let mut long_cs = valid_video_config();
    long_cs.codec_string = "a".repeat(MAX_CODEC_STRING_BYTES + 1);
    assert_eq!(
        ServerControl::VideoConfigReady(long_cs).validate(),
        Err(ControlValidationError::InvalidVideoConfig("codec_string"))
    );
    let bad_ch = AudioConfig {
        channels: 0,
        ..AudioConfig::default()
    };
    assert_eq!(
        ServerControl::StreamStarted {
            session_epoch: SessionEpoch(1),
            video_codec: VideoCodec::H264,
            audio: Some(bad_ch),
            audio_muted: false,
        }
        .validate(),
        Err(ControlValidationError::InvalidAudioConfig("channels"))
    );
    let bad_fms = AudioConfig {
        frame_ms: 0,
        ..AudioConfig::default()
    };
    assert_eq!(
        ServerControl::StreamStarted {
            session_epoch: SessionEpoch(1),
            video_codec: VideoCodec::H264,
            audio: Some(bad_fms),
            audio_muted: false,
        }
        .validate(),
        Err(ControlValidationError::InvalidAudioConfig("frame_ms"))
    );
    let exact_video = ClientControl::Hello {
        session_token: SessionToken::new([1u8; 16]),
        viewer_name: None,
        supported_video: vec![VideoCodec::H264; MAX_CODEC_LIST_LEN],
        supported_audio: vec![AudioCodec::Opus; MAX_CODEC_LIST_LEN],
    };
    assert!(exact_video.validate().is_ok());
    let too_many_video = ClientControl::Hello {
        session_token: SessionToken::new([1u8; 16]),
        viewer_name: None,
        supported_video: vec![VideoCodec::H264; MAX_CODEC_LIST_LEN + 1],
        supported_audio: vec![],
    };
    assert_eq!(
        too_many_video.validate(),
        Err(ControlValidationError::InvalidCodecList)
    );
    // [PROTO-4] StreamWelcome::Live cross-field checks.
    let mut wrong_codec_cfg = valid_video_config();
    wrong_codec_cfg.codec = VideoCodec::H264;
    assert_eq!(
        ServerControl::Welcome {
            viewer_id: 1,
            state: StreamWelcome::Live {
                session_epoch: SessionEpoch(3),
                video_codec: VideoCodec::Av1,
                video_config: Some(wrong_codec_cfg),
                audio: None,
                audio_muted: false,
            },
            viewer_count: 1,
        }
        .validate(),
        Err(ControlValidationError::MismatchedVideoConfig("codec"))
    );
    let mut wrong_epoch_cfg = valid_video_config();
    wrong_epoch_cfg.session_epoch = SessionEpoch(9);
    assert_eq!(
        ServerControl::Welcome {
            viewer_id: 1,
            state: StreamWelcome::Live {
                session_epoch: SessionEpoch(3),
                video_codec: VideoCodec::Av1,
                video_config: Some(wrong_epoch_cfg),
                audio: None,
                audio_muted: false,
            },
            viewer_count: 1,
        }
        .validate(),
        Err(ControlValidationError::MismatchedVideoConfig(
            "session_epoch"
        ))
    );
    let mut invalid_vcfg = valid_video_config();
    invalid_vcfg.width = 0;
    assert_eq!(
        ServerControl::Welcome {
            viewer_id: 1,
            state: StreamWelcome::Live {
                session_epoch: SessionEpoch(3),
                video_codec: VideoCodec::Av1,
                video_config: Some(invalid_vcfg),
                audio: None,
                audio_muted: false,
            },
            viewer_count: 1,
        }
        .validate(),
        Err(ControlValidationError::InvalidVideoConfig("dimensions"))
    );
    assert_eq!(
        ServerControl::Welcome {
            viewer_id: 1,
            state: StreamWelcome::Live {
                session_epoch: SessionEpoch(3),
                video_codec: VideoCodec::Av1,
                video_config: None,
                audio: Some(AudioConfig {
                    sample_rate: 0,
                    ..AudioConfig::default()
                }),
                audio_muted: false,
            },
            viewer_count: 1,
        }
        .validate(),
        Err(ControlValidationError::InvalidAudioConfig("sample_rate"))
    );
    assert!(
        ClientControl::RequestKeyframe {
            last_good_frame_id: None,
            reason: KeyframeReason::Initial,
        }
        .validate()
        .is_ok()
    );
    assert!(
        ClientControl::Ping {
            nonce: 1,
            client_time_us: 2,
        }
        .validate()
        .is_ok()
    );
    assert!(
        ServerControl::StreamStandby { viewer_count: 0 }
            .validate()
            .is_ok()
    );
    assert!(
        ServerControl::AudioMuteChanged { muted: true }
            .validate()
            .is_ok()
    );
    assert!(
        ServerControl::Pong {
            nonce: 1,
            client_time_us: 2,
            server_time_us: 3,
        }
        .validate()
        .is_ok()
    );
    assert!(
        ServerControl::HostStats {
            active_bitrate_kbps: 8000,
            viewer_count: 1,
            active_codec: Some(VideoCodec::H264),
            audio_muted: false,
        }
        .validate()
        .is_ok()
    );
}

proptest! {
    #[test]
    fn receiver_stats_loss_permille_validation_matches_bound(loss in any::<u16>()) {
        let msg = ClientControl::ReceiverStats {
            rtt_ms: None,
            loss_permille: loss,
            jitter_ms: 0,
            recv_kbps: 0,
            dropped_frames: 0,
            decoded_fps: 0,
        };
        prop_assert_eq!(msg.validate().is_ok(), loss <= 1000);
    }
}
