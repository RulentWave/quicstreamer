#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use proptest::prelude::*;

use super::*;

/// Baseline video frame payload used across framing tests.
const SAMPLE_VIDEO_PAYLOAD: &[u8] = &[0x00, 0x00, 0x01, 0x65, 0xAA, 0xBB, 0xCC];
/// Baseline audio frame payload used across framing tests.
const SAMPLE_AUDIO_PAYLOAD: &[u8] = &[0xF8, 0x01, 0x02, 0x03];
/// Baseline monotonic PTS in microseconds.
const SAMPLE_PTS_US: u64 = 123_456_789;

#[test]
fn session_epoch_rfc1982_wraparound_and_ambiguity() {
    let e0 = SessionEpoch(0);
    let e1 = SessionEpoch(1);
    let max = SessionEpoch(u16::MAX);

    assert_eq!(max.next(), e0);
    assert!(e0.is_newer_than(max));
    assert!(max.is_older_than(e0));
    assert!(e1.is_newer_than(e0));
    assert!(e0.is_older_or_eq(e0));
    assert!(e0.is_older_or_eq(e1));
    assert!(!e1.is_older_or_eq(e0));

    // Exact half-range ambiguity (0x8000) returns EpochOrder::Ambiguous.
    let half = SessionEpoch(0x8000);
    assert_eq!(e0.cmp_rfc1982(half), EpochOrder::Ambiguous);
    assert_eq!(half.cmp_rfc1982(e0), EpochOrder::Ambiguous);
    assert!(!e0.is_newer_than(half));
    assert!(!half.is_newer_than(e0));
    assert!(!e0.is_older_than(half));
    assert!(!half.is_older_than(e0));
    assert!(!e0.is_older_or_eq(half));

    // Just inside half-range is ordered.
    let almost_half = SessionEpoch(0x7FFF);
    assert_eq!(almost_half.cmp_rfc1982(e0), EpochOrder::Newer);
    assert_eq!(e0.cmp_rfc1982(almost_half), EpochOrder::Older);
    assert!(almost_half.is_newer_than(e0));
    assert!(e0.is_older_than(almost_half));
}

#[test]
fn media_header_roundtrip_and_rejection_boundaries() {
    let hdr = MediaFrameHeader::try_new(
        MediaKind::Video,
        true,
        VideoCodec::H264.id(),
        SessionEpoch(u16::MAX),
        42,
        SAMPLE_VIDEO_PAYLOAD.len(),
        SAMPLE_PTS_US,
    )
    .unwrap();
    let mut raw = [0u8; MEDIA_FRAME_HEADER_LEN];
    hdr.encode(&mut raw);
    let decoded = MediaFrameHeader::decode(&raw).unwrap();
    assert_eq!(decoded, hdr);
    assert!(decoded.is_keyframe());
    assert_eq!(decoded.flags(), FLAG_KEYFRAME);
    assert_eq!(decoded.kind(), MediaKind::Video);
    assert_eq!(MediaKind::from_u8(1), Some(MediaKind::Video));
    assert_eq!(MediaKind::from_u8(2), Some(MediaKind::Audio));
    assert_eq!(MediaKind::Video.as_u8(), 1);
    assert_eq!(MediaKind::Audio.as_u8(), 2);
    assert_eq!(MAX_VIDEO_FRAME_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_AUDIO_FRAME_BYTES, 64 * 1024);
    assert_eq!(decoded.codec_id(), VideoCodec::H264.id());
    assert_eq!(decoded.session_epoch(), SessionEpoch(u16::MAX));
    assert_eq!(decoded.frame_id(), 42);
    assert_eq!(decoded.payload_len(), SAMPLE_VIDEO_PAYLOAD.len());
    assert_eq!(
        decoded.payload_len_u32(),
        u32::try_from(SAMPLE_VIDEO_PAYLOAD.len()).unwrap()
    );
    assert_eq!(decoded.pts_us(), SAMPLE_PTS_US);

    let non_key = MediaFrameHeader::try_new(
        MediaKind::Video,
        false,
        VideoCodec::H264.id(),
        SessionEpoch(1),
        1,
        0,
        0,
    )
    .unwrap();
    assert_eq!(non_key.flags(), 0);
    assert!(!non_key.is_keyframe());

    // Bad magic.
    let mut bad_magic = raw;
    bad_magic[0] = 0x52;
    assert_eq!(
        MediaFrameHeader::decode(&bad_magic),
        Err(MediaError::BadMagic(0x52))
    );

    // Bad kind.
    let mut bad_kind = raw;
    bad_kind[1] = 3;
    assert_eq!(
        MediaFrameHeader::decode(&bad_kind),
        Err(MediaError::BadKind(3))
    );

    // Reserved flag bit.
    let mut bad_flags = raw;
    bad_flags[2] = 0x02;
    assert_eq!(
        MediaFrameHeader::decode(&bad_flags),
        Err(MediaError::ReservedFlags(0x02))
    );

    // Bad codec ID for Video vs Audio.
    let mut bad_codec = raw;
    bad_codec[3] = 99;
    assert_eq!(
        MediaFrameHeader::decode(&bad_codec),
        Err(MediaError::BadCodecId {
            kind: MediaKind::Video,
            codec_id: 99
        })
    );
    assert_eq!(
        MediaFrameHeader::try_new(
            MediaKind::Audio,
            false,
            VideoCodec::H264.id(),
            SessionEpoch(1),
            0,
            4,
            0
        ),
        Err(MediaError::BadCodecId {
            kind: MediaKind::Audio,
            codec_id: VideoCodec::H264.id()
        })
    );

    // Non-zero reserved bytes [10..12].
    let mut bad_reserved = raw;
    bad_reserved[11] = 1;
    assert_eq!(
        MediaFrameHeader::decode(&bad_reserved),
        Err(MediaError::ReservedBytes(1))
    );

    // Exact max boundary allowed; max + 1 rejected for both Video and Audio.
    assert!(
        MediaFrameHeader::try_new(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            SessionEpoch(1),
            1,
            MAX_VIDEO_FRAME_BYTES,
            0
        )
        .is_ok()
    );
    assert_eq!(
        MediaFrameHeader::try_new(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            SessionEpoch(1),
            1,
            MAX_VIDEO_FRAME_BYTES + 1,
            0
        ),
        Err(MediaError::PayloadTooLarge {
            kind: MediaKind::Video,
            len: MAX_VIDEO_FRAME_BYTES + 1,
            limit: MAX_VIDEO_FRAME_BYTES
        })
    );
    assert!(
        MediaFrameHeader::try_new(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            SessionEpoch(1),
            1,
            MAX_AUDIO_FRAME_BYTES,
            0
        )
        .is_ok()
    );
    assert_eq!(
        MediaFrameHeader::try_new(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            SessionEpoch(1),
            1,
            MAX_AUDIO_FRAME_BYTES + 1,
            0
        ),
        Err(MediaError::PayloadTooLarge {
            kind: MediaKind::Audio,
            len: MAX_AUDIO_FRAME_BYTES + 1,
            limit: MAX_AUDIO_FRAME_BYTES
        })
    );
}

#[tokio::test]
async fn async_media_frame_roundtrip_and_oversized_rejected_before_alloc() {
    let (mut writer, mut reader) = tokio::io::duplex(4096);
    let hdr = MediaFrameHeader::try_new(
        MediaKind::Video,
        false,
        VideoCodec::Vp9.id(),
        SessionEpoch(7),
        10,
        SAMPLE_VIDEO_PAYLOAD.len(),
        SAMPLE_PTS_US,
    )
    .unwrap();
    write_media_frame(&mut writer, &hdr, SAMPLE_VIDEO_PAYLOAD)
        .await
        .unwrap();
    let frame = read_media_frame(&mut reader).await.unwrap();
    assert_eq!(frame.header, hdr);
    assert_eq!(frame.payload.as_ref(), SAMPLE_VIDEO_PAYLOAD);

    // Mismatched payload length (both shorter and longer) fails closed with PayloadLengthMismatch.
    let short_err = write_media_frame(&mut writer, &hdr, SAMPLE_AUDIO_PAYLOAD)
        .await
        .unwrap_err();
    assert!(matches!(
        short_err,
        MediaIoError::Format(MediaError::PayloadLengthMismatch {
            expected,
            actual
        }) if expected == SAMPLE_VIDEO_PAYLOAD.len() && actual == SAMPLE_AUDIO_PAYLOAD.len()
    ));
    let long_payload = [0x11u8; 16];
    let long_err = hdr.encode_frame(&long_payload).unwrap_err();
    assert_eq!(
        long_err,
        MediaError::PayloadLengthMismatch {
            expected: SAMPLE_VIDEO_PAYLOAD.len(),
            actual: long_payload.len(),
        }
    );

    // Oversized header on read fails before attempting to read/allocate payload bytes.
    let (mut raw_w, mut raw_r) = tokio::io::duplex(128);
    let mut oversized = [0u8; MEDIA_FRAME_HEADER_LEN];
    oversized[0] = MEDIA_MAGIC;
    oversized[1] = MediaKind::Video.as_u8();
    oversized[3] = VideoCodec::H264.id();
    let bad_len = u32::try_from(MAX_VIDEO_FRAME_BYTES + 1)
        .unwrap()
        .to_be_bytes();
    oversized[12..16].copy_from_slice(&bad_len);
    tokio::io::AsyncWriteExt::write_all(&mut raw_w, &oversized)
        .await
        .unwrap();
    let read_err = read_media_frame(&mut raw_r).await.unwrap_err();
    assert!(matches!(
        read_err,
        MediaIoError::Format(MediaError::PayloadTooLarge { .. })
    ));

    // encode_frame produces header || payload.
    let encoded = hdr.encode_frame(SAMPLE_VIDEO_PAYLOAD).unwrap();
    assert_eq!(
        encoded.len(),
        MEDIA_FRAME_HEADER_LEN + SAMPLE_VIDEO_PAYLOAD.len()
    );
    assert_eq!(&encoded[MEDIA_FRAME_HEADER_LEN..], SAMPLE_VIDEO_PAYLOAD);
}

#[test]
fn video_session_gate_handles_epoch_transitions_and_keyframe_gating() {
    let mut gate = VideoSessionGate::new();
    let make_hdr = |kind, is_key, codec_id, epoch, frame_id, pts_us| {
        MediaFrameHeader::try_new(
            kind,
            is_key,
            codec_id,
            SessionEpoch(epoch),
            frame_id,
            4,
            pts_us,
        )
        .unwrap()
    };

    // Non-video rejected without corrupting state.
    let audio_hdr = make_hdr(MediaKind::Audio, false, AudioCodec::Opus.id(), 1, 0, 10);
    assert_eq!(
        gate.accept_frame(&audio_hdr),
        GateDecision::Drop(DropReason::WrongMediaKind)
    );

    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(5)),
        EpochUpdate::Applied
    );
    assert_eq!(gate.expected_epoch(), Some(SessionEpoch(5)));
    assert_eq!(gate.expected_codec(), Some(VideoCodec::H264));
    assert_eq!(gate.expected_codec_id(), Some(VideoCodec::H264.id()));
    assert!(gate.is_awaiting_keyframe());
    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(5)),
        EpochUpdate::Unchanged
    );

    // Delta before initial keyframe is dropped and counted.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            false,
            VideoCodec::H264.id(),
            5,
            1,
            100
        )),
        GateDecision::Drop(DropReason::AwaitingKeyframe)
    );
    // Stale epoch is dropped.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::H264.id(),
            4,
            2,
            200
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    // Wrong codec on same epoch is dropped.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Vp9.id(),
            5,
            3,
            300
        )),
        GateDecision::Drop(DropReason::CodecMismatch)
    );
    // Keyframe on expected epoch opens the gate.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::H264.id(),
            5,
            4,
            400
        )),
        GateDecision::Accept
    );
    assert!(!gate.is_awaiting_keyframe());
    assert_eq!(gate.last_good_frame_id(), Some(4));

    // Following delta passes.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            false,
            VideoCodec::H264.id(),
            5,
            5,
            500
        )),
        GateDecision::Accept
    );

    // Strictly newer epoch arriving ahead of control plane advances monotonically and re-gates.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            false,
            VideoCodec::Av1.id(),
            6,
            1,
            600
        )),
        GateDecision::Drop(DropReason::AwaitingKeyframe)
    );
    assert_eq!(gate.expected_epoch(), Some(SessionEpoch(6)));
    assert_eq!(gate.expected_codec_id(), Some(VideoCodec::Av1.id()));
    assert!(gate.is_awaiting_keyframe());

    // Late control message for older epoch 5 is ignored.
    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(5)),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(gate.expected_epoch(), Some(SessionEpoch(6)));

    // Keyframe on epoch 6 succeeds.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            6,
            2,
            700
        )),
        GateDecision::Accept
    );

    // Stats reflect accumulated traffic (7 video frames * (hdr + 4)) and reset cleanly.
    let stats = gate.take_stats_window();
    assert_eq!(stats.received_frames, 3);
    assert_eq!(stats.dropped_frames, 2);
    assert_eq!(stats.last_pts_us, 700);
    let expected_video_bytes = 7 * (u64::try_from(MEDIA_FRAME_HEADER_LEN).unwrap() + 4);
    assert_eq!(stats.received_bytes, expected_video_bytes);
    assert_eq!(gate.take_stats_window(), MediaStatsWindow::default());

    // Standby clears expected session state but remembers last_epoch so delayed frames drop.
    gate.enter_standby();
    assert_eq!(gate.expected_epoch(), None);
    assert_eq!(gate.expected_codec_id(), None);
    assert!(gate.is_awaiting_keyframe());
    assert_eq!(gate.last_good_frame_id(), None);

    // Delayed video keyframe from ended epoch 6 and older epoch 5 must drop.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            6,
            9,
            800
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            5,
            9,
            801
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    // Audio frames during Standby must drop; wrong media kind returns WrongMediaKind.
    assert_eq!(
        gate.accept_audio_frame(&make_hdr(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            7,
            1,
            802
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    assert_eq!(
        gate.accept_audio_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            7,
            1,
            803
        )),
        GateDecision::Drop(DropReason::WrongMediaKind)
    );

    // Strictly newer epoch 7 racing ahead of control plane advances cleanly into Live.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Vp9.id(),
            7,
            1,
            900
        )),
        GateDecision::Accept
    );
    assert_eq!(gate.expected_epoch(), Some(SessionEpoch(7)));
    assert_eq!(gate.expected_codec_id(), Some(VideoCodec::Vp9.id()));
    assert!(!gate.is_awaiting_keyframe());

    // Audio from older epoch 6 drops; audio from epoch 7 accepts and records bytes.
    assert_eq!(
        gate.accept_audio_frame(&make_hdr(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            6,
            2,
            901
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    assert_eq!(
        gate.accept_audio_frame(&make_hdr(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            7,
            2,
            902
        )),
        GateDecision::Accept
    );
    let post = gate.take_stats_window();
    assert!(post.received_bytes >= u64::try_from(2 * (MEDIA_FRAME_HEADER_LEN + 4)).unwrap());

    // [PROTO-1]/[PROTO-2]/[PROTO-3] regressions: ambiguous epochs, future audio, standby resurrection.
    let ambig = SessionEpoch(7u16.wrapping_add(0x8000));
    assert_eq!(
        gate.set_expected(VideoCodec::H264, ambig),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(gate.expected_epoch(), Some(SessionEpoch(7)));
    // Ambiguous epoch with mismatched codec while `!awaiting_keyframe` must fail closed.
    assert!(!gate.is_awaiting_keyframe());
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::H264.id(),
            ambig.0,
            10,
            1000
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    // Future audio & ambiguous audio while Live must fail closed.
    assert_eq!(
        gate.accept_audio_frame(&make_hdr(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            8,
            11,
            1001
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    assert_eq!(
        gate.accept_audio_frame(&make_hdr(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            ambig.0,
            12,
            1002
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    // mark_awaiting_keyframe re-gates deltas cleanly.
    gate.mark_awaiting_keyframe();
    assert!(gate.is_awaiting_keyframe());
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            false,
            VideoCodec::Vp9.id(),
            7,
            13,
            1003
        )),
        GateDecision::Drop(DropReason::AwaitingKeyframe)
    );
    // Standby rejects same-epoch and ambiguous set_expected resurrection, allows strictly newer.
    gate.enter_standby();
    assert_eq!(
        gate.set_expected(VideoCodec::Vp9, SessionEpoch(7)),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(
        gate.set_expected(VideoCodec::Vp9, ambig),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Vp9.id(),
            ambig.0,
            14,
            1004
        )),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    assert_eq!(gate.expected_epoch(), None);
    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(8)),
        EpochUpdate::Applied
    );
    assert_eq!(gate.expected_epoch(), Some(SessionEpoch(8)));
    assert_eq!(gate.expected_codec(), Some(VideoCodec::H264));
}

#[test]
fn uni_stream_preface_roundtrips_and_rejects_bad_kind() {
    for kind in [MediaKind::Video, MediaKind::Audio] {
        for epoch in [0u16, 1, 0x7FFF, 0x8000, u16::MAX] {
            let encoded = encode_uni_stream_preface(kind, SessionEpoch(epoch));
            assert_eq!(
                decode_uni_stream_preface(&encoded),
                Ok((kind, SessionEpoch(epoch)))
            );
        }
    }
    assert_eq!(
        decode_uni_stream_preface(&[9, 0, 1]),
        Err(MediaError::BadKind(9))
    );
}

#[test]
fn video_session_gate_codec_authority_and_full_set_expected_matrix() {
    let make_hdr = |kind, is_key, codec_id, epoch, frame_id, pts_us| {
        MediaFrameHeader::try_new(
            kind,
            is_key,
            codec_id,
            SessionEpoch(epoch),
            frame_id,
            4,
            pts_us,
        )
        .unwrap()
    };

    // Double enter_standby is idempotent and preserves last_epoch.
    let mut gate = VideoSessionGate::new();
    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(10)),
        EpochUpdate::Applied
    );
    gate.enter_standby();
    gate.enter_standby();
    assert_eq!(
        gate.set_expected(VideoCodec::Vp9, SessionEpoch(9)),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(
        gate.set_expected(VideoCodec::Vp9, SessionEpoch(10)),
        EpochUpdate::IgnoredStale
    );

    // Frame-first Provisional (11, H264) -> set_expected(Vp9, 11) corrects to Confirmed.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::H264.id(),
            11,
            1,
            100
        )),
        GateDecision::Accept
    );
    assert_eq!(
        gate.set_expected(VideoCodec::Vp9, SessionEpoch(11)),
        EpochUpdate::Applied
    );
    assert_eq!(gate.expected_codec(), Some(VideoCodec::Vp9));
    // Now Confirmed: conflicting same-epoch control message fails closed.
    assert_eq!(
        gate.set_expected(VideoCodec::Av1, SessionEpoch(11)),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(gate.expected_codec(), Some(VideoCodec::Vp9));

    // Required PROTO-2 sequence: Provisional (12, H264) -> set_expected(H264, 12) promotes
    // to Confirmed while returning Unchanged -> set_expected(Vp9, 12) returns IgnoredStale.
    assert_eq!(
        gate.accept_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::H264.id(),
            12,
            2,
            200
        )),
        GateDecision::Accept
    );
    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(12)),
        EpochUpdate::Unchanged
    );
    assert_eq!(
        gate.set_expected(VideoCodec::Vp9, SessionEpoch(12)),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(gate.expected_codec(), Some(VideoCodec::H264));

    // Live + Newer updates epoch and codec.
    assert_eq!(
        gate.set_expected(VideoCodec::Av1, SessionEpoch(13)),
        EpochUpdate::Applied
    );
    assert_eq!(gate.expected_epoch(), Some(SessionEpoch(13)));
    assert_eq!(gate.expected_codec(), Some(VideoCodec::Av1));

    // Live + Older and Live + Ambiguous are IgnoredStale.
    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(12)),
        EpochUpdate::IgnoredStale
    );
    assert_eq!(
        gate.set_expected(VideoCodec::H264, SessionEpoch(13u16.wrapping_add(0x8000))),
        EpochUpdate::IgnoredStale
    );

    // Symmetric wire-byte accounting on both accepted and dropped audio frames.
    let _ = gate.take_stats_window();
    let audio_stale = make_hdr(MediaKind::Audio, false, AudioCodec::Opus.id(), 12, 1, 300);
    assert_eq!(
        gate.accept_audio_frame(&audio_stale),
        GateDecision::Drop(DropReason::StaleEpoch)
    );
    let audio_ok = make_hdr(MediaKind::Audio, false, AudioCodec::Opus.id(), 13, 2, 301);
    assert_eq!(gate.accept_audio_frame(&audio_ok), GateDecision::Accept);
    let wire_stats = gate.take_stats_window();
    assert_eq!(
        wire_stats.received_bytes,
        2 * (u64::try_from(MEDIA_FRAME_HEADER_LEN).unwrap() + 4)
    );

    // Wrong media kind does NOT count wire bytes.
    assert_eq!(
        gate.accept_audio_frame(&make_hdr(
            MediaKind::Video,
            true,
            VideoCodec::Av1.id(),
            13,
            3,
            302
        )),
        GateDecision::Drop(DropReason::WrongMediaKind)
    );
    assert_eq!(gate.take_stats_window().received_bytes, 0);
}

proptest! {
    #[test]
    fn header_decode_never_panics_and_roundtrips_valid(raw in any::<[u8; MEDIA_FRAME_HEADER_LEN]>()) {
        if let Ok(hdr) = MediaFrameHeader::decode(&raw) {
            let mut out = [0u8; MEDIA_FRAME_HEADER_LEN];
            hdr.encode(&mut out);
            prop_assert_eq!(out, raw);
            prop_assert!(hdr.payload_len() <= hdr.kind().max_frame_bytes());
        }
    }

    #[test]
    fn session_epoch_antisymmetry_property(a in any::<u16>(), b in any::<u16>()) {
        let ea = SessionEpoch(a);
        let eb = SessionEpoch(b);
        prop_assert!(!(ea.is_newer_than(eb) && eb.is_newer_than(ea)));
        prop_assert_eq!(ea.is_older_than(eb), eb.is_newer_than(ea));
        prop_assert_eq!(ea.is_older_or_eq(eb), ea == eb || eb.is_newer_than(ea));
    }
}
