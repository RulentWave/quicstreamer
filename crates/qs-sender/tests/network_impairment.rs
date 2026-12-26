#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use qs_proto::{
    AudioCodec, DropReason, GateDecision, MAX_AUDIO_FRAME_BYTES, MAX_VIDEO_FRAME_BYTES,
    MEDIA_FRAME_HEADER_LEN, MEDIA_MAGIC, MediaError, MediaFrameHeader, MediaIoError, MediaKind,
    SessionEpoch, VideoCodec, VideoSessionGate, read_media_frame, write_media_frame,
};
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn reliable_stream_framing_rejects_truncation_corruption_and_oversized_frames() {
    // Truncated stream fails cleanly with Io(UnexpectedEof).
    let (mut w, mut r) = tokio::io::duplex(64);
    w.write_all(&[MEDIA_MAGIC, MediaKind::Video.as_u8(), 0, 1])
        .await
        .unwrap();
    drop(w);
    let err = read_media_frame(&mut r).await.unwrap_err();
    assert!(matches!(err, MediaIoError::Io(_)));

    // Multiple sequential frames decode in exact order with no loss or corruption.
    let (mut w2, mut r2) = tokio::io::duplex(16 * 1024);
    for i in 0u32..32 {
        let payload = vec![u8::try_from(i).unwrap(); 128];
        let hdr = MediaFrameHeader::try_new(
            MediaKind::Video,
            i % 8 == 0,
            VideoCodec::H264.id(),
            SessionEpoch(10),
            i,
            payload.len(),
            u64::from(i) * 16_666,
        )
        .unwrap();
        write_media_frame(&mut w2, &hdr, &payload).await.unwrap();
    }
    for i in 0u32..32 {
        let f = read_media_frame(&mut r2).await.unwrap();
        assert_eq!(f.header.frame_id(), i);
        assert_eq!(f.header.is_keyframe(), i % 8 == 0);
        assert_eq!(f.payload.len(), 128);
        assert!(f.payload.iter().all(|&b| b == u8::try_from(i).unwrap()));
    }

    // Oversized audio frame rejected before payload allocation.
    let (mut w3, mut r3) = tokio::io::duplex(64);
    let mut bad_hdr = [0u8; MEDIA_FRAME_HEADER_LEN];
    bad_hdr[0] = MEDIA_MAGIC;
    bad_hdr[1] = MediaKind::Audio.as_u8();
    bad_hdr[3] = AudioCodec::Opus.id();
    let too_big = u32::try_from(MAX_AUDIO_FRAME_BYTES + 1)
        .unwrap()
        .to_be_bytes();
    bad_hdr[12..16].copy_from_slice(&too_big);
    w3.write_all(&bad_hdr).await.unwrap();
    let err3 = read_media_frame(&mut r3).await.unwrap_err();
    assert!(matches!(
        err3,
        MediaIoError::Format(MediaError::PayloadTooLarge {
            kind: MediaKind::Audio,
            ..
        })
    ));

    // Exact MAX_VIDEO_FRAME_BYTES header allowed; +1 rejected.
    assert!(
        MediaFrameHeader::try_new(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            SessionEpoch(1),
            0,
            MAX_VIDEO_FRAME_BYTES,
            0
        )
        .is_ok()
    );
    assert!(
        MediaFrameHeader::try_new(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            SessionEpoch(1),
            0,
            MAX_VIDEO_FRAME_BYTES + 1,
            0
        )
        .is_err()
    );
}

#[test]
fn video_session_gate_epoch_wraparound_and_standby_isolation() {
    let mut gate = VideoSessionGate::new();
    let mk_v = |epoch: u16, codec: VideoCodec, key: bool, id: u32| {
        MediaFrameHeader::try_new(
            MediaKind::Video,
            key,
            codec.id(),
            SessionEpoch(epoch),
            id,
            8,
            u64::from(id) * 16_666,
        )
        .unwrap()
    };
    let mk_a = |epoch: u16, id: u32| {
        MediaFrameHeader::try_new(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            SessionEpoch(epoch),
            id,
            4,
            u64::from(id) * 20_000,
        )
        .unwrap()
    };

    gate.set_expected(VideoCodec::H264, SessionEpoch(u16::MAX));
    assert_eq!(
        gate.accept_frame(&mk_v(u16::MAX, VideoCodec::H264, false, 1)),
        GateDecision::Drop(DropReason::AwaitingKeyframe)
    );
    assert_eq!(
        gate.accept_frame(&mk_v(u16::MAX, VideoCodec::H264, true, 2)),
        GateDecision::Accept
    );
    assert_eq!(
        gate.accept_audio_frame(&mk_a(u16::MAX, 1)),
        GateDecision::Accept
    );

    // Return to Standby -> late frames from u16::MAX are dropped.
    gate.enter_standby();
    assert_eq!(
        gate.accept_frame(&mk_v(u16::MAX, VideoCodec::H264, true, 3)),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    assert_eq!(
        gate.accept_audio_frame(&mk_a(0, 2)),
        GateDecision::Drop(DropReason::StaleEpoch)
    );

    // Wraparound to epoch 0 with VP9 advances cleanly and gates deltas until keyframe.
    assert_eq!(
        gate.accept_frame(&mk_v(0, VideoCodec::Vp9, false, 1)),
        GateDecision::Drop(DropReason::AwaitingKeyframe)
    );
    assert_eq!(
        gate.accept_frame(&mk_v(0, VideoCodec::Vp9, true, 2)),
        GateDecision::Accept
    );
    assert_eq!(
        gate.accept_audio_frame(&mk_a(u16::MAX, 3)),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    assert_eq!(gate.accept_audio_frame(&mk_a(0, 3)), GateDecision::Accept);
}
