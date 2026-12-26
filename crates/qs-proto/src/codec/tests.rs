#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::HashSet;

use proptest::prelude::*;

use super::*;

/// Valid H.264 High@L4.0 Annex-B SPS used as baseline fixture.
const H264_SPS_HIGH_L40: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9];
/// Valid HEVC Main@L4.0 Annex-B SPS used as baseline fixture.
const H265_SPS_MAIN_L120: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x78,
];
/// Valid reduced-still-picture AV1 sequence header OBU (profile 0, level 8, 8-bit).
const AV1_SEQ_REDUCED: &[u8] = &[0x0A, 0x02, 0b0001_1010, 0x00];
/// Minimal AV1 frame OBU (type 6, has_size = 1, 2-byte payload).
const AV1_FRAME_OBU: &[u8] = &[0x32, 0x02, 0xAA, 0xBB];

#[test]
fn video_codec_metadata_is_bijective_and_unique() {
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut keys = HashSet::new();
    for c in VideoCodec::ALL {
        assert_eq!(VideoCodec::from_id(c.id()), Some(c));
        assert!(ids.insert(c.id()));
        assert!(!c.default_codec_string().is_empty());
        assert!(names.insert(c.display_name()));
        assert!(keys.insert(c.config_key()));
    }
    assert_eq!(VideoCodec::from_id(0), None);
    assert_eq!(VideoCodec::from_id(5), None);
    assert_eq!(VideoCodec::H264.default_codec_string(), "avc1.640028");
    assert_eq!(VideoCodec::H265.default_codec_string(), "hev1.1.6.L120.90");
    assert_eq!(VideoCodec::Vp9.default_codec_string(), "vp09.00.41.08");
    assert_eq!(VideoCodec::Av1.default_codec_string(), "av01.0.08M.08");
    assert_eq!(AudioCodec::Opus.id(), 1);
    assert_eq!(
        AudioCodec::from_id(AudioCodec::Opus.id()),
        Some(AudioCodec::Opus)
    );
    assert_eq!(AudioCodec::from_id(0), None);
    assert_eq!(AudioCodec::from_id(2), None);
}

#[test]
fn check_viewer_codec_compatibility_exhaustive_matrix() {
    // Exhaustive Cartesian product over all 4 host codecs x all 16 viewer subsets (64 cases).
    for host in VideoCodec::ALL {
        for mask in 0u8..16 {
            let viewer: Vec<VideoCodec> = VideoCodec::ALL
                .into_iter()
                .enumerate()
                .filter(|(idx, _)| (mask & (1u8 << idx)) != 0)
                .map(|(_, codec)| codec)
                .collect();
            let got = check_viewer_codec_compatibility(host, &viewer);
            let expected_ok = viewer.contains(&host);
            assert_eq!(got.is_ok(), expected_ok, "host={host:?} viewer={viewer:?}");
            if let Err(err) = got {
                let msg = err.to_string();
                assert!(msg.contains(host.display_name()));
                if viewer.is_empty() {
                    assert!(msg.contains("none"));
                } else {
                    for vc in &viewer {
                        assert!(msg.contains(vc.display_name()));
                    }
                }
            }
        }
    }
}

#[test]
fn parses_h264_sps_and_rejects_bad_or_truncated_nals() {
    assert_eq!(
        h264_codec_string_from_annexb(H264_SPS_HIGH_L40).as_deref(),
        Some("avc1.640028")
    );

    let short_sc = [0x00, 0x00, 0x01, 0x27, 0x42, 0xE0, 0x1F, 0x8D];
    assert_eq!(
        h264_codec_string_from_annexb(&short_sc).as_deref(),
        Some("avc1.42e01f")
    );

    let bad_fzb = [0x00, 0x00, 0x00, 0x01, 0xE7, 0x64, 0x00, 0x28];
    assert_eq!(h264_codec_string_from_annexb(&bad_fzb), None);

    let trunc = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE,
    ];
    assert_eq!(h264_codec_string_from_annexb(&trunc), None);

    for empty in [
        &[0x00, 0x00, 0x01, 0x00, 0x00, 0x01][..],
        &[0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01][..],
        &[0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01][..],
    ] {
        assert_eq!(h264_codec_string_from_annexb(empty), None);
        assert_eq!(h265_codec_string_from_annexb(empty), None);
        let mut with_sps = empty.to_vec();
        with_sps.extend_from_slice(&[0x67, 0x64, 0x00, 0x28, 0xAC]);
        assert_eq!(
            h264_codec_string_from_annexb(&with_sps).as_deref(),
            Some("avc1.640028")
        );
        let mut with_hevc = empty.to_vec();
        with_hevc.extend_from_slice(&[
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x78,
        ]);
        assert_eq!(
            h265_codec_string_from_annexb(&with_hevc).as_deref(),
            Some("hev1.1.6.L120.90")
        );
    }
}

#[test]
fn parses_h265_sps_and_rejects_bad_or_truncated_nals() {
    assert_eq!(
        h265_codec_string_from_annexb(H265_SPS_MAIN_L120).as_deref(),
        Some("hev1.1.6.L120.90")
    );

    let sps_main10_epb = [
        0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x22, 0x20, 0x00, 0x00, 0x03, 0x00, 0xB0, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x96,
    ];
    assert_eq!(
        h265_codec_string_from_annexb(&sps_main10_epb).as_deref(),
        Some("hev1.2.4.H150.B0")
    );

    let bad_fzb = [
        0x00, 0x00, 0x00, 0x01, 0xC2, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x78,
    ];
    assert_eq!(h265_codec_string_from_annexb(&bad_fzb), None);

    let bad_tid = [
        0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x78,
    ];
    assert_eq!(h265_codec_string_from_annexb(&bad_tid), None);

    let trunc = [0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60];
    assert_eq!(h265_codec_string_from_annexb(&trunc), None);

    let trunc_next_nal = [
        0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x01, 0x44, 0x01,
    ];
    assert_eq!(h265_codec_string_from_annexb(&trunc_next_nal), None);

    let bad_sublayers = [
        0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x0F, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x78,
    ];
    assert_eq!(h265_codec_string_from_annexb(&bad_sublayers), None);

    let bad_epb = [
        0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x04, 0x90, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x78,
    ];
    assert_eq!(h265_codec_string_from_annexb(&bad_epb), None);

    let dangling_epb = [
        0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x03,
    ];
    assert_eq!(h265_codec_string_from_annexb(&dangling_epb), None);

    let literal_epb3 = [
        0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x00, 0x00, 0x03, 0x03, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x78,
    ];
    assert_eq!(
        h265_codec_string_from_annexb(&literal_epb3).as_deref(),
        Some("hev1.1.C00000.L120.0")
    );

    let mut layered = vec![
        0x00, 0x00, 0x00, 0x01, 0x42, 0x09, 0x01, 0xC2, 0x00, 0x00, 0x00, 0x01, 0xFF, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xAA,
    ];
    layered.extend_from_slice(H265_SPS_MAIN_L120);
    assert_eq!(
        h265_codec_string_from_annexb(&layered).as_deref(),
        Some("hev1.1.6.L120.90")
    );

    // High bit of nuh_layer_id set in nal_hdr0 (0x43, 0x01 -> layer_id = 32, must be skipped).
    let mut high_layer = vec![
        0x00, 0x00, 0x00, 0x01, 0x43, 0x01, 0x01, 0xC2, 0x00, 0x00, 0x00, 0x01, 0xFF, 0x00, 0x00,
        0x00, 0x00, 0x00, 0xAA,
    ];
    high_layer.extend_from_slice(H265_SPS_MAIN_L120);
    assert_eq!(
        h265_codec_string_from_annexb(&high_layer).as_deref(),
        Some("hev1.1.6.L120.90")
    );

    for (bits, ch) in [(0b01 << 6, "A"), (0b10 << 6, "B"), (0b11 << 6, "C")] {
        let sps = [
            0x00,
            0x00,
            0x00,
            0x01,
            0x42,
            0x01,
            0x01,
            bits | 0x04,
            0x00,
            0x00,
            0x03,
            0x00,
            0x01,
            0x80,
            0x00,
            0x05,
            0x00,
            0x00,
            0x00,
            0x7B,
        ];
        assert_eq!(
            h265_codec_string_from_annexb(&sps),
            Some(format!("hev1.{ch}4.80000000.L123.80.0.5"))
        );
    }
}

#[test]
fn parses_av1_reduced_and_normal_and_rejects_reserved_profile() {
    assert_eq!(
        av1_codec_string_from_obu(AV1_SEQ_REDUCED).as_deref(),
        Some("av01.0.08M.08")
    );

    let bad_profile = [0x0A, 0x02, 0b0111_1010, 0x00];
    assert_eq!(av1_codec_string_from_obu(&bad_profile), None);

    let payload = [0x00, 0x00, 0x00, 0b0100_1100];
    let mut tu = vec![0x12, 0x00, 0x0A, payload.len() as u8];
    tu.extend_from_slice(&payload);

    assert_eq!(
        av1_codec_string_from_obu(&tu).as_deref(),
        Some("av01.0.09H.08")
    );
    let extracted = extract_av1_sequence_header(&tu).unwrap();
    assert_eq!(extracted[0], 0x0A);
    assert_eq!(extracted[2..], payload);
}

#[test]
fn av1_uvlc_consumes_terminating_one_and_leb128_caps_u32() {
    let bytes = [0x00, 0x00, 0x00, 0x00, 0b1101_0000];
    let mut br = BitReader::new(&bytes);
    assert_eq!(br.read_uvlc(), Some((1u64 << 32) - 1));
    assert_eq!(br.read_bits(3), Some(0b101));

    let too_big = [0x80, 0x80, 0x80, 0x80, 0x10];
    assert_eq!(read_leb128(&too_big, 0), None);
    let max_u32 = [0xFF, 0xFF, 0xFF, 0xFF, 0x0F];
    assert_eq!(read_leb128(&max_u32, 0), Some((u32::MAX, 5)));
}

#[test]
fn ensure_av1_sequence_header_respects_temporal_delimiter() {
    let mut td_tu = vec![0x12, 0x00];
    td_tu.extend_from_slice(AV1_FRAME_OBU);
    let patched = ensure_av1_sequence_header(&td_tu, AV1_SEQ_REDUCED).unwrap();
    assert_eq!(&patched[0..2], &[0x12, 0x00]);
    assert_eq!(&patched[2..6], AV1_SEQ_REDUCED);
    assert_eq!(&patched[6..], AV1_FRAME_OBU);

    let patched2 = ensure_av1_sequence_header(AV1_FRAME_OBU, AV1_SEQ_REDUCED).unwrap();
    assert_eq!(&patched2[0..4], AV1_SEQ_REDUCED);
    assert_eq!(&patched2[4..], AV1_FRAME_OBU);

    assert_eq!(ensure_av1_sequence_header(&patched, AV1_SEQ_REDUCED), None);

    let sizeless = [0x08, 0b0001_1010, 0x00];
    assert_eq!(ensure_av1_sequence_header(AV1_FRAME_OBU, &sizeless), None);
    assert_eq!(ensure_av1_sequence_header(AV1_FRAME_OBU, &[]), None);
    assert_eq!(
        ensure_av1_sequence_header(AV1_FRAME_OBU, AV1_FRAME_OBU),
        None
    );
    let trailing = [0x0A, 0x02, 0b0001_1010, 0x00, 0xFF];
    assert_eq!(ensure_av1_sequence_header(AV1_FRAME_OBU, &trailing), None);

    // [PROTO-3] Reject sizeless TD with trailing bytes, TD followed by corrupt byte, and TD-only.
    let sizeless_td_with_data = [0x10, 0x32, 0x02, 0xAA, 0xBB];
    assert_eq!(
        ensure_av1_sequence_header(&sizeless_td_with_data, AV1_SEQ_REDUCED),
        None
    );
    let td_with_corrupt_tail = [0x12, 0x00, 0xFF];
    assert_eq!(
        ensure_av1_sequence_header(&td_with_corrupt_tail, AV1_SEQ_REDUCED),
        None
    );
    let td_only = [0x12, 0x00];
    assert_eq!(ensure_av1_sequence_header(&td_only, AV1_SEQ_REDUCED), None);
    // [PROTO-1] Empty TU must not synthesize a sequence-header-only packet.
    assert_eq!(find_av1_sequence_header(&[]), None);
    assert_eq!(ensure_av1_sequence_header(&[], AV1_SEQ_REDUCED), None);
}

struct Av1BitWriter(Vec<u8>, usize);
impl Av1BitWriter {
    fn new() -> Self {
        Self(Vec::new(), 0)
    }

    fn push(&mut self, val: u64, n: usize) {
        for i in (0..n).rev() {
            let bit = ((val >> i) & 1) as u8;
            if self.1.is_multiple_of(8) {
                self.0.push(0);
            }
            let byte = self.0.last_mut().unwrap();
            *byte |= bit << (7 - (self.1 % 8));
            self.1 += 1;
        }
    }
}

#[test]
fn parses_av1_timing_info_and_10bit_color_config() {
    let mut bw = Av1BitWriter::new();
    bw.push(0, 3);
    bw.push(0, 1);
    bw.push(0, 1);
    bw.push(1, 1);
    bw.push(1, 32);
    bw.push(60, 32);
    bw.push(1, 1);
    bw.push(1, 1);
    bw.push(1, 1);
    bw.push(7, 5);
    bw.push(1, 32);
    bw.push(7, 5);
    bw.push(7, 5);
    bw.push(1, 1);
    bw.push(0, 5);
    bw.push(0, 12);
    bw.push(8, 5);
    bw.push(0, 1);
    bw.push(1, 1);
    bw.push(0, 8 + 8 + 1);
    bw.push(1, 1);
    bw.push(3, 4);
    bw.push(0, 4);
    bw.push(0, 4);
    bw.push(0, 1);
    bw.push(0, 1);
    bw.push(0, 1);
    bw.push(0, 3);
    bw.push(0, 4);
    bw.push(0, 1);
    bw.push(1, 1);
    bw.push(1, 1);
    bw.push(0, 3);
    bw.push(1, 1);

    let mut tu = vec![0x0A, bw.0.len() as u8];
    tu.extend_from_slice(&bw.0);
    assert_eq!(
        av1_codec_string_from_obu(&tu).as_deref(),
        Some("av01.0.08M.10")
    );
}

#[test]
fn parses_av1_profiles_bit_depths_and_optional_flags() {
    // Profile matrix: High 8/10-bit, Professional 8/10/12-bit, reduced_still_picture_header == 1,
    // plus has_extension == 1.
    for (profile, high_bd, twelve_bd, use_ext, expected) in [
        (1, 0, None, false, "av01.1.08M.08"),
        (1, 1, None, true, "av01.1.08M.10"),
        (2, 0, None, false, "av01.2.08M.08"),
        (2, 1, Some(0), false, "av01.2.08M.10"),
        (2, 1, Some(1), true, "av01.2.08M.12"),
    ] {
        let mut bw = Av1BitWriter::new();
        bw.push(profile, 3);
        bw.push(0, 1); // still_picture
        bw.push(1, 1); // reduced_still_picture_header = 1
        bw.push(8, 5); // seq_level_idx_0
        bw.push(0, 4); // frame_width_bits_minus_1
        bw.push(0, 4); // frame_height_bits_minus_1
        bw.push(0, 1); // max_frame_width_minus_1
        bw.push(0, 1); // max_frame_height_minus_1
        bw.push(0, 3); // superblock/filter_intra/intra_edge_filter
        bw.push(0, 3); // superres/cdef/restoration
        bw.push(high_bd, 1);
        if let Some(tb) = twelve_bd {
            bw.push(tb, 1);
        }
        let mut tu = if use_ext {
            vec![0x0E, 0x00, bw.0.len() as u8]
        } else {
            vec![0x0A, bw.0.len() as u8]
        };
        tu.extend_from_slice(&bw.0);
        assert_eq!(av1_codec_string_from_obu(&tu).as_deref(), Some(expected));
    }

    // Full header: timing_info=0, initial_display_delay=0, operating_points_cnt_minus_1=1,
    // frame_id_numbers_present=1, enable_order_hint=1, seq_choose_screen_content_tools=0 (force=1),
    // seq_choose_integer_mv=0, Professional 12-bit.
    let mut bw = Av1BitWriter::new();
    bw.push(2, 3); // Professional
    bw.push(0, 1); // still_picture
    bw.push(0, 1); // reduced_still_picture_header = 0
    bw.push(0, 1); // timing_info_present = 0
    bw.push(0, 1); // initial_display_delay_present = 0
    bw.push(1, 5); // operating_points_cnt_minus_1 = 1 (2 ops)
    // op 0: level=8, tier=1
    bw.push(0, 12);
    bw.push(8, 5);
    bw.push(1, 1);
    // op 1: level=5 (no tier bit)
    bw.push(1, 12);
    bw.push(5, 5);
    // parse_av1_bit_depth
    bw.push(0, 4); // frame_width_bits_minus_1
    bw.push(0, 4); // frame_height_bits_minus_1
    bw.push(0, 1); // max_frame_width_minus_1
    bw.push(0, 1); // max_frame_height_minus_1
    bw.push(1, 1); // frame_id_numbers_present = 1
    bw.push(0, 7); // delta + additional frame id lengths
    bw.push(0, 3); // superblock/filter_intra/intra_edge_filter
    bw.push(0, 4); // interintra/masked/warped/dual
    bw.push(1, 1); // enable_order_hint = 1
    bw.push(0, 2); // enable_jnt_comp, enable_ref_frame_mvs
    bw.push(0, 1); // seq_choose_screen_content_tools = 0
    bw.push(1, 1); // seq_force_screen_content_tools = 1
    bw.push(0, 1); // seq_choose_integer_mv = 0
    bw.push(0, 1); // seq_force_integer_mv
    bw.push(0, 3); // order_hint_bits_minus_1
    bw.push(0, 3); // superres/cdef/restoration
    bw.push(1, 1); // high_bitdepth = 1
    bw.push(1, 1); // twelve_bit = 1
    let mut tu = vec![0x0A, bw.0.len() as u8];
    tu.extend_from_slice(&bw.0);
    assert_eq!(
        av1_codec_string_from_obu(&tu).as_deref(),
        Some("av01.2.08H.12")
    );
}

proptest! {
    #[test]
    fn codec_parsers_never_panic_on_arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..128)) {
        let _ = h264_codec_string_from_annexb(&data);
        let _ = h265_codec_string_from_annexb(&data);
        let _ = av1_codec_string_from_obu(&data);
        let _ = find_av1_sequence_header(&data);
        let _ = ensure_av1_sequence_header(&data, AV1_SEQ_REDUCED);
    }

    #[test]
    fn video_codec_from_id_matches_only_known_ids(id in any::<u8>()) {
        let parsed = VideoCodec::from_id(id);
        match parsed {
            Some(c) => prop_assert_eq!(c.id(), id),
            None => prop_assert!(!(1..=4).contains(&id)),
        }
    }
}
