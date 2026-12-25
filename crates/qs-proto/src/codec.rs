use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum VideoCodec {
    Av1 = 1,
    H264 = 2,
}

impl VideoCodec {
    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Av1),
            2 => Some(Self::H264),
            _ => None,
        }
    }

    pub fn id(self) -> u8 {
        self as u8
    }

    pub fn default_codec_string(self) -> &'static str {
        match self {
            Self::Av1 => "av01.0.08M.08",
            Self::H264 => "avc1.640028",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Av1 => "AV1",
            Self::H264 => "H.264",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum AudioCodec {
    Opus = 1,
}

impl AudioCodec {
    pub fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Opus),
            _ => None,
        }
    }

    pub fn id(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec_string: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_ms: u16,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
            frame_ms: 20,
        }
    }
}

/// Multi-viewer codec negotiator that keeps AV1 when every connected viewer
/// supports it and downgrades to H.264 if any viewer lacks AV1 support.
#[derive(Debug, Clone)]
pub struct CodecNegotiator {
    preferred: VideoCodec,
    force_codec: Option<VideoCodec>,
}

impl CodecNegotiator {
    pub fn new(preferred: VideoCodec, force_codec: Option<VideoCodec>) -> Self {
        Self {
            preferred,
            force_codec,
        }
    }

    pub fn negotiate<'a, I>(&self, viewer_caps: I) -> VideoCodec
    where
        I: IntoIterator<Item = &'a [VideoCodec]>,
    {
        if let Some(forced) = self.force_codec {
            return forced;
        }
        let mut any = false;
        let mut all_av1 = true;
        let mut all_h264 = true;
        for caps in viewer_caps {
            any = true;
            if !caps.contains(&VideoCodec::Av1) {
                all_av1 = false;
            }
            if !caps.contains(&VideoCodec::H264) {
                all_h264 = false;
            }
        }
        if !any {
            return self.preferred;
        }
        if self.preferred == VideoCodec::Av1 && all_av1 {
            VideoCodec::Av1
        } else if all_h264 {
            VideoCodec::H264
        } else if all_av1 {
            VideoCodec::Av1
        } else {
            self.preferred
        }
    }
}

/// Extract a WebCodecs `avc1.PPCCLL` codec string from an H.264 Annex-B access unit.
pub fn h264_codec_string_from_annexb(au: &[u8]) -> Option<String> {
    let mut i = 0;
    while i + 3 < au.len() {
        let (sc_len, nal_start) = if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            (3, i + 3)
        } else if i + 4 < au.len()
            && au[i] == 0
            && au[i + 1] == 0
            && au[i + 2] == 0
            && au[i + 3] == 1
        {
            (4, i + 4)
        } else {
            i += 1;
            continue;
        };

        if nal_start < au.len() {
            let nal_hdr = au[nal_start];
            let forbidden_zero = (nal_hdr & 0x80) != 0;
            let nal_type = nal_hdr & 0x1F;
            if !forbidden_zero && nal_type == 7 {
                // Find the end of this NAL unit before reading SPS header bytes.
                let nal_end = find_next_start_code(au, nal_start + 1).unwrap_or(au.len());
                if nal_end >= nal_start + 4 {
                    return Some(format!(
                        "avc1.{:02x}{:02x}{:02x}",
                        au[nal_start + 1],
                        au[nal_start + 2],
                        au[nal_start + 3]
                    ));
                }
            }
        }
        i += sc_len;
    }
    None
}

fn find_next_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut j = from;
    while j + 2 < data.len() {
        if data[j] == 0 && data[j + 1] == 0 {
            if data[j + 2] == 1 {
                return Some(j);
            }
            if j + 3 < data.len() && data[j + 2] == 0 && data[j + 3] == 1 {
                return Some(j);
            }
        }
        j += 1;
    }
    None
}

/// Read an unsigned LEB128 integer obeying AV1 §4.10.5 (`value <= u32::MAX`).
fn read_leb128(data: &[u8], offset: usize) -> Option<(u32, usize)> {
    let mut value: u64 = 0;
    for i in 0..8usize {
        let idx = offset.checked_add(i)?;
        let b = *data.get(idx)?;
        value |= u64::from(b & 0x7F) << (i * 7);
        if b & 0x80 == 0 {
            let v32 = u32::try_from(value).ok()?;
            return Some((v32, i + 1));
        }
    }
    None
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let b = *self.data.get(byte_idx)?;
        self.bit_pos = self.bit_pos.checked_add(1)?;
        Some((b >> bit_idx) & 1)
    }

    fn read_bits(&mut self, n: usize) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.read_bit()?);
        }
        Some(v)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        let total_bits = self.data.len().checked_mul(8)?;
        let next = self.bit_pos.checked_add(n)?;
        if next > total_bits {
            return None;
        }
        self.bit_pos = next;
        Some(())
    }

    /// AV1 §4.10.3 `uvlc()`: always consumes the terminating `1` bit.
    fn read_uvlc(&mut self) -> Option<u64> {
        let mut leading_zeros = 0usize;
        loop {
            let bit = self.read_bit()?;
            if bit == 1 {
                break;
            }
            leading_zeros = leading_zeros.saturating_add(1);
        }
        if leading_zeros >= 32 {
            return Some((1u64 << 32) - 1);
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let val = self.read_bits(leading_zeros)?;
        Some(val + (1u64 << leading_zeros) - 1)
    }
}

/// Inspect the first OBU at `pos`, returning `(obu_type, obu_end)`.
fn next_obu(tu: &[u8], pos: usize) -> Option<(u8, usize)> {
    let header = *tu.get(pos)?;
    if (header & 0x80) != 0 {
        return None;
    }
    let obu_type = (header >> 3) & 0x0F;
    let has_extension = (header & 0x04) != 0;
    let has_size = (header & 0x02) != 0;
    let mut hdr_end = pos.checked_add(1)?;
    if has_extension {
        if hdr_end >= tu.len() {
            return None;
        }
        hdr_end = hdr_end.checked_add(1)?;
    }
    let payload_len = if has_size {
        let (sz, consumed) = read_leb128(tu, hdr_end)?;
        hdr_end = hdr_end.checked_add(consumed)?;
        usize::try_from(sz).ok()?
    } else {
        tu.len().checked_sub(hdr_end)?
    };
    let obu_end = hdr_end.checked_add(payload_len)?;
    if obu_end > tu.len() {
        return None;
    }
    Some((obu_type, obu_end))
}

/// Borrowed lookup for `OBU_SEQUENCE_HEADER` inside an AV1 `obu-stream` temporal unit.
pub fn find_av1_sequence_header(tu: &[u8]) -> Option<&[u8]> {
    let mut pos = 0;
    while pos < tu.len() {
        let (obu_type, obu_end) = next_obu(tu, pos)?;
        if obu_type == 1 {
            return Some(&tu[pos..obu_end]);
        }
        pos = obu_end;
    }
    None
}

/// Owned copy of `OBU_SEQUENCE_HEADER` for caching across keyframes.
pub fn extract_av1_sequence_header(tu: &[u8]) -> Option<Vec<u8>> {
    find_av1_sequence_header(tu).map(|s| s.to_vec())
}

/// Ensure an AV1 `obu-stream` temporal unit contains an `OBU_SEQUENCE_HEADER`.
/// Per AV1 §7.5, if the TU begins with `OBU_TEMPORAL_DELIMITER` (type 2), the
/// sequence header is inserted immediately *after* the temporal delimiter.
pub fn ensure_av1_sequence_header(tu: &[u8], seq: &[u8]) -> Option<Vec<u8>> {
    if seq.is_empty() || (seq[0] & 0x02) == 0 || next_obu(seq, 0) != Some((1, seq.len())) {
        return None;
    }
    if find_av1_sequence_header(tu).is_some() {
        return None;
    }
    let insert_at = if let Some((obu_type, obu_end)) = next_obu(tu, 0)
        && obu_type == 2
    {
        obu_end
    } else {
        0
    };
    let mut out = Vec::with_capacity(tu.len() + seq.len());
    out.extend_from_slice(&tu[..insert_at]);
    out.extend_from_slice(seq);
    out.extend_from_slice(&tu[insert_at..]);
    Some(out)
}

/// Parse an AV1 `OBU_SEQUENCE_HEADER` inside an `obu-stream` temporal unit and
/// return a WebCodecs codec string such as `av01.0.08M.08`.
pub fn av1_codec_string_from_obu(tu: &[u8]) -> Option<String> {
    let seq_obu = find_av1_sequence_header(tu)?;
    let header = seq_obu[0];
    let has_extension = (header & 0x04) != 0;
    let has_size = (header & 0x02) != 0;
    let mut payload_start = 1usize;
    if has_extension {
        payload_start += 1;
    }
    if has_size {
        let (_, consumed) = read_leb128(seq_obu, payload_start)?;
        payload_start += consumed;
    }
    let payload = seq_obu.get(payload_start..)?;
    let mut br = BitReader::new(payload);

    let seq_profile = br.read_bits(3)?;
    if seq_profile > 2 {
        return None;
    }
    let _still_picture = br.read_bit()?;
    let reduced_still_picture_header = br.read_bit()?;

    let (seq_level_idx_0, seq_tier_0) = if reduced_still_picture_header == 1 {
        (br.read_bits(5)?, 0u8)
    } else {
        let timing_info_present = br.read_bit()?;
        let decoder_model_info_present = if timing_info_present == 1 {
            br.skip_bits(64)?;
            if br.read_bit()? == 1 {
                let _ = br.read_uvlc()?;
            }
            br.read_bit()?
        } else {
            0
        };
        let buffer_delay_length_minus_1 = if decoder_model_info_present == 1 {
            let bdl = br.read_bits(5)?;
            br.skip_bits(42)?;
            bdl as usize
        } else {
            0
        };
        let initial_display_delay_present = br.read_bit()?;
        let operating_points_cnt_minus_1 = br.read_bits(5)?;
        let mut level0 = 8u64;
        let mut tier0 = 0u8;
        for i in 0..=operating_points_cnt_minus_1 {
            let _idc = br.read_bits(12)?;
            let level = br.read_bits(5)?;
            let tier = if level > 7 { br.read_bit()? } else { 0 };
            if decoder_model_info_present == 1 && br.read_bit()? == 1 {
                let n = buffer_delay_length_minus_1 + 1;
                br.skip_bits(n * 2 + 1)?;
            }
            if initial_display_delay_present == 1 && br.read_bit()? == 1 {
                br.skip_bits(4)?;
            }
            if i == 0 {
                level0 = level;
                tier0 = tier;
            }
        }
        (level0, tier0)
    };

    // Attempt to parse through to color_config() bit depth (AV1 §5.5.1).
    let bit_depth =
        parse_av1_bit_depth(&mut br, seq_profile, reduced_still_picture_header).unwrap_or(8);
    let tier_ch = if seq_tier_0 == 0 { 'M' } else { 'H' };
    Some(format!(
        "av01.{seq_profile}.{seq_level_idx_0:02}{tier_ch}.{bit_depth:02}"
    ))
}

fn parse_av1_bit_depth(
    br: &mut BitReader<'_>,
    seq_profile: u64,
    reduced_still_picture_header: u8,
) -> Option<u8> {
    let frame_width_bits_minus_1 = br.read_bits(4)? as usize;
    let frame_height_bits_minus_1 = br.read_bits(4)? as usize;
    br.skip_bits(frame_width_bits_minus_1 + 1)?;
    br.skip_bits(frame_height_bits_minus_1 + 1)?;
    if reduced_still_picture_header == 0 {
        let frame_id_numbers_present = br.read_bit()?;
        if frame_id_numbers_present == 1 {
            br.skip_bits(7)?; // delta_frame_id_length_minus_2 (4) + additional_frame_id_length_minus_1 (3)
        }
    }
    br.skip_bits(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    if reduced_still_picture_header == 0 {
        br.skip_bits(4)?; // interintra, masked_compound, warped_motion, dual_filter
        let enable_order_hint = br.read_bit()?;
        if enable_order_hint == 1 {
            br.skip_bits(2)?; // enable_jnt_comp, enable_ref_frame_mvs
        }
        let seq_choose_screen_content_tools = br.read_bit()?;
        let seq_force_screen_content_tools = if seq_choose_screen_content_tools == 1 {
            2
        } else {
            br.read_bit()?
        };
        if seq_force_screen_content_tools > 0 {
            let seq_choose_integer_mv = br.read_bit()?;
            if seq_choose_integer_mv == 0 {
                br.skip_bits(1)?;
            }
        }
        if enable_order_hint == 1 {
            br.skip_bits(3)?; // order_hint_bits_minus_1
        }
    }
    br.skip_bits(3)?; // enable_superres, enable_cdef, enable_restoration
    // color_config()
    let high_bitdepth = br.read_bit()?;
    if seq_profile == 2 && high_bitdepth == 1 {
        let twelve_bit = br.read_bit()?;
        Some(if twelve_bit == 1 { 12 } else { 10 })
    } else if seq_profile <= 2 {
        Some(if high_bitdepth == 1 { 10 } else { 8 })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_negotiation_matrix() {
        for preferred in [VideoCodec::Av1, VideoCodec::H264] {
            let neg = CodecNegotiator::new(preferred, None);
            assert_eq!(neg.negotiate([] as [&[VideoCodec]; 0]), preferred);
            assert_eq!(neg.negotiate([[].as_slice()]), preferred);
            assert_eq!(
                neg.negotiate([[VideoCodec::Av1].as_slice(), [VideoCodec::H264].as_slice(),]),
                preferred
            );
            assert_eq!(
                neg.negotiate([
                    [VideoCodec::Av1, VideoCodec::H264].as_slice(),
                    [VideoCodec::H264].as_slice(),
                ]),
                VideoCodec::H264
            );
            assert_eq!(
                neg.negotiate([[VideoCodec::Av1].as_slice()]),
                VideoCodec::Av1
            );
            assert_eq!(
                neg.negotiate([[VideoCodec::Av1, VideoCodec::H264].as_slice()]),
                preferred
            );

            for forced in [VideoCodec::Av1, VideoCodec::H264] {
                let fneg = CodecNegotiator::new(preferred, Some(forced));
                assert_eq!(
                    fneg.negotiate([[VideoCodec::Av1, VideoCodec::H264].as_slice()]),
                    forced
                );
            }
        }
    }

    #[test]
    fn parses_h264_sps_and_rejects_bad_or_truncated_nals() {
        let au = [0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9];
        assert_eq!(
            h264_codec_string_from_annexb(&au).as_deref(),
            Some("avc1.640028")
        );

        let short_sc = [0x00, 0x00, 0x01, 0x27, 0x42, 0xE0, 0x1F, 0x8D];
        assert_eq!(
            h264_codec_string_from_annexb(&short_sc).as_deref(),
            Some("avc1.42e01f")
        );

        // forbidden_zero_bit = 1 (0xE7) must be rejected.
        let bad_fzb = [0x00, 0x00, 0x00, 0x01, 0xE7, 0x64, 0x00, 0x28];
        assert_eq!(h264_codec_string_from_annexb(&bad_fzb), None);

        // Truncated SPS immediately followed by another start code must be rejected.
        let trunc = [
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEE,
        ];
        assert_eq!(h264_codec_string_from_annexb(&trunc), None);
    }

    #[test]
    fn parses_av1_reduced_and_normal_and_rejects_reserved_profile() {
        // Reduced still picture header: profile=0, still=1, reduced=1, level=8
        let obu_reduced = [0x0A, 0x02, 0b0001_1010, 0x00];
        assert_eq!(
            av1_codec_string_from_obu(&obu_reduced).as_deref(),
            Some("av01.0.08M.08")
        );

        // Reserved profile=3 must be rejected.
        let bad_profile = [0x0A, 0x02, 0b0111_1010, 0x00];
        assert_eq!(av1_codec_string_from_obu(&bad_profile), None);

        // Non-reduced header with level=9, tier=1.
        let payload = [0x00, 0x00, 0x00, 0b0100_1100];
        let mut tu = vec![0x12, 0x00]; // OBU_TEMPORAL_DELIMITER (type 2, size 0)
        tu.push(0x0A); // OBU_SEQUENCE_HEADER (type 1, has_size=1)
        tu.push(payload.len() as u8);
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
        // 32 zero bits + terminating 1 bit + 3 marker bits (101)
        let bytes = [0x00, 0x00, 0x00, 0x00, 0b1101_0000];
        let mut br = BitReader::new(&bytes);
        assert_eq!(br.read_uvlc(), Some((1u64 << 32) - 1));
        assert_eq!(br.read_bits(3), Some(0b101));

        // leb128 > u32::MAX (0x1_0000_0000 = 5 bytes) must fail.
        let too_big = [0x80, 0x80, 0x80, 0x80, 0x10];
        assert_eq!(read_leb128(&too_big, 0), None);
        // u32::MAX (0xFFFF_FFFF) succeeds.
        let max_u32 = [0xFF, 0xFF, 0xFF, 0xFF, 0x0F];
        assert_eq!(read_leb128(&max_u32, 0), Some((u32::MAX, 5)));
    }

    #[test]
    fn ensure_av1_sequence_header_respects_temporal_delimiter() {
        let seq = [0x0A, 0x02, 0b0001_1010, 0x00];
        let frame_obu = [0x32, 0x02, 0xAA, 0xBB]; // OBU_FRAME (type 6)

        // TU starting with temporal delimiter keeps TD first!
        let mut td_tu = vec![0x12, 0x00];
        td_tu.extend_from_slice(&frame_obu);
        let patched = ensure_av1_sequence_header(&td_tu, &seq).unwrap();
        assert_eq!(&patched[0..2], &[0x12, 0x00]);
        assert_eq!(&patched[2..6], &seq);
        assert_eq!(&patched[6..], &frame_obu);

        // TU without TD prepends seq.
        let patched2 = ensure_av1_sequence_header(&frame_obu, &seq).unwrap();
        assert_eq!(&patched2[0..4], &seq);
        assert_eq!(&patched2[4..], &frame_obu);

        // TU already containing sequence header returns None.
        assert_eq!(ensure_av1_sequence_header(&patched, &seq), None);

        // Sizeless, empty, non-seq, and trailing-garbage seq headers must fail closed.
        let sizeless = [0x08, 0b0001_1010, 0x00];
        assert_eq!(ensure_av1_sequence_header(&frame_obu, &sizeless), None);
        assert_eq!(ensure_av1_sequence_header(&frame_obu, &[]), None);
        assert_eq!(ensure_av1_sequence_header(&frame_obu, &frame_obu), None);
        let trailing = [0x0A, 0x02, 0b0001_1010, 0x00, 0xFF];
        assert_eq!(ensure_av1_sequence_header(&frame_obu, &trailing), None);
    }

    #[test]
    fn parses_av1_timing_info_and_10bit_color_config() {
        // Build a bitstream for seq_profile=0, still=0, reduced=0, timing=1,
        // dec_model=1, init_display=1, op_cnt_minus_1=0, level=8, tier=0,
        // plus color_config with high_bitdepth=1 (10-bit).
        struct BitWriter(Vec<u8>, usize);
        impl BitWriter {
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
        let mut bw = BitWriter(Vec::new(), 0);
        bw.push(0, 3); // seq_profile = 0
        bw.push(0, 1); // still_picture = 0
        bw.push(0, 1); // reduced_still_picture_header = 0
        bw.push(1, 1); // timing_info_present = 1
        bw.push(1, 32); // num_units_in_display_tick
        bw.push(60, 32); // time_scale
        bw.push(1, 1); // equal_picture_interval = 1
        bw.push(1, 1); // uvlc(0)
        bw.push(1, 1); // decoder_model_info_present = 1
        bw.push(7, 5); // buffer_delay_length_minus_1 = 7 (n=8)
        bw.push(1, 32); // num_units_in_decoding_tick
        bw.push(7, 5); // buffer_removal_time_length_minus_1
        bw.push(7, 5); // frame_presentation_time_length_minus_1
        bw.push(1, 1); // initial_display_delay_present = 1
        bw.push(0, 5); // operating_points_cnt_minus_1 = 0
        bw.push(0, 12); // op_idc
        bw.push(8, 5); // level = 8
        bw.push(0, 1); // tier = 0 (M)
        bw.push(1, 1); // op_decoder_model_present = 1
        bw.push(0, 8 + 8 + 1); // decoder/encoder delay + low_delay
        bw.push(1, 1); // initial_display_delay_present_for_this_op = 1
        bw.push(3, 4); // initial_display_delay_minus_1
        // frame size bits
        bw.push(0, 4); // frame_width_bits_minus_1
        bw.push(0, 4); // frame_height_bits_minus_1
        bw.push(0, 1); // max_frame_width_minus_1
        bw.push(0, 1); // max_frame_height_minus_1
        bw.push(0, 1); // frame_id_numbers_present = 0
        bw.push(0, 3); // superblock, filter_intra, intra_edge
        bw.push(0, 4); // interintra..dual_filter
        bw.push(0, 1); // enable_order_hint = 0
        bw.push(1, 1); // seq_choose_screen_content_tools = 1 (-> SELECT = 2 > 0)
        bw.push(1, 1); // seq_choose_integer_mv = 1
        bw.push(0, 3); // superres, cdef, restoration
        bw.push(1, 1); // high_bitdepth = 1 (10-bit)

        let mut tu = vec![0x0A, bw.0.len() as u8];
        tu.extend_from_slice(&bw.0);
        assert_eq!(
            av1_codec_string_from_obu(&tu).as_deref(),
            Some("av01.0.08M.10")
        );
    }
}
