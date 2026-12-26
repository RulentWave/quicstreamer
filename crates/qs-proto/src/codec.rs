use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::media::SessionEpoch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum VideoCodec {
    Av1 = 1,
    H264 = 2,
    H265 = 3,
    Vp9 = 4,
}

impl VideoCodec {
    /// All supported video codecs in preferred priority order.
    pub const ALL: [VideoCodec; 4] = [Self::Av1, Self::H265, Self::H264, Self::Vp9];

    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Av1),
            2 => Some(Self::H264),
            3 => Some(Self::H265),
            4 => Some(Self::Vp9),
            _ => None,
        }
    }

    pub const fn id(self) -> u8 {
        self as u8
    }

    pub const fn default_codec_string(self) -> &'static str {
        match self {
            Self::Av1 => "av01.0.08M.08",
            Self::H264 => "avc1.640028",
            Self::H265 => "hev1.1.6.L120.90",
            Self::Vp9 => "vp09.00.41.08",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Av1 => "AV1",
            Self::H264 => "H.264",
            Self::H265 => "H.265",
            Self::Vp9 => "VP9",
        }
    }

    pub const fn config_key(self) -> &'static str {
        match self {
            Self::Av1 => "av1",
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Vp9 => "vp9",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum AudioCodec {
    Opus = 1,
}

impl AudioCodec {
    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::Opus),
            _ => None,
        }
    }

    pub const fn id(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub codec: VideoCodec,
    pub session_epoch: SessionEpoch,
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

/// Error returned when a viewer does not support the host's configured codec.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("viewer does not support host codec {host_codec} (viewer supports: {viewer_codecs})")]
pub struct IncompatibleCodecError {
    pub host_codec: &'static str,
    pub viewer_codecs: String,
}

/// Verify that `viewer_supported` includes the host's chosen `host_codec`.
/// Fails closed with a clear human-readable reason for `ServerControl::Rejected`.
pub fn check_viewer_codec_compatibility(
    host_codec: VideoCodec,
    viewer_supported: &[VideoCodec],
) -> Result<(), IncompatibleCodecError> {
    if viewer_supported.contains(&host_codec) {
        return Ok(());
    }
    let viewer_codecs = if viewer_supported.is_empty() {
        "none".to_string()
    } else {
        viewer_supported
            .iter()
            .map(|c| c.display_name())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(IncompatibleCodecError {
        host_codec: host_codec.display_name(),
        viewer_codecs,
    })
}

fn starts_with_3_start_code(data: &[u8], pos: usize) -> bool {
    matches!(data.get(pos..pos.saturating_add(3)), Some([0, 0, 1]))
}

fn starts_with_4_start_code(data: &[u8], pos: usize) -> bool {
    matches!(data.get(pos..pos.saturating_add(4)), Some([0, 0, 0, 1]))
}

/// Locate the next Annex-B NAL unit slice starting at or after `from`, returning
/// `(nal_slice, next_search_pos)`.
fn next_annexb_nal(au: &[u8], from: usize) -> Option<(&[u8], usize)> {
    let mut i = from;
    while i.saturating_add(3) <= au.len() {
        let nal_start = if starts_with_3_start_code(au, i) {
            i.checked_add(3)?
        } else if starts_with_4_start_code(au, i) {
            i.checked_add(4)?
        } else {
            i = i.checked_add(1)?;
            continue;
        };
        if nal_start >= au.len() {
            return None;
        }
        let nal_end = find_next_start_code(au, nal_start).unwrap_or(au.len());
        if nal_end == nal_start {
            // Skip empty NALs from back-to-back Annex-B start codes so callers never see `&[]`.
            i = nal_end;
            continue;
        }
        return Some((au.get(nal_start..nal_end)?, nal_end));
    }
    None
}

/// Extract a WebCodecs `avc1.PPCCLL` codec string from an H.264 Annex-B access unit.
pub fn h264_codec_string_from_annexb(au: &[u8]) -> Option<String> {
    let mut pos = 0;
    while let Some((nal, next_pos)) = next_annexb_nal(au, pos) {
        if let &[nal_hdr, b1, b2, b3, ..] = nal {
            let forbidden_zero = (nal_hdr & 0x80) != 0;
            let nal_type = nal_hdr & 0x1F;
            if !forbidden_zero && nal_type == 7 {
                return Some(format!("avc1.{b1:02x}{b2:02x}{b3:02x}"));
            }
        }
        pos = next_pos;
    }
    None
}

/// Strip H.265 emulation prevention bytes (`00 00 03 X` -> `00 00 X`) up to `N`
/// RBSP bytes without allocating. Rejects illegal `00 00 03 X` where `X > 0x03`
/// per ISO/IEC 23008-2 §7.4.1, and returns `None` if fewer than `N` RBSP bytes exist.
fn strip_epb_prefix<const N: usize>(raw: &[u8]) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    let mut written = 0usize;
    let mut zeros = 0usize;
    let mut pending_epb = false;
    for &b in raw {
        if pending_epb {
            if b > 0x03 {
                return None;
            }
            pending_epb = false;
            *out.get_mut(written)? = b;
            written = written.checked_add(1)?;
            if written == N {
                return Some(out);
            }
            zeros = usize::from(b == 0);
            continue;
        }
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            pending_epb = true;
            continue;
        }
        *out.get_mut(written)? = b;
        written = written.checked_add(1)?;
        if written == N {
            return Some(out);
        }
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    None
}

/// Extract a WebCodecs `hev1.<space><profile>.<compat>.<tier><level>.<constraints>`
/// codec string from an H.265/HEVC Annex-B access unit (ISO/IEC 14496-15 §E.3).
pub fn h265_codec_string_from_annexb(au: &[u8]) -> Option<String> {
    let mut pos = 0;
    while let Some((nal, next_pos)) = next_annexb_nal(au, pos) {
        if let &[nal_hdr0, nal_hdr1, ref rest @ ..] = nal {
            let forbidden_zero = (nal_hdr0 & 0x80) != 0;
            let nal_type = (nal_hdr0 >> 1) & 0x3F;
            let nuh_layer_id = ((nal_hdr0 & 0x01) << 5) | (nal_hdr1 >> 3);
            let temporal_id_plus1 = nal_hdr1 & 0x07;
            if !forbidden_zero
                && nal_type == 33
                && nuh_layer_id == 0
                && temporal_id_plus1 != 0
                && let Some(rbsp) = strip_epb_prefix::<13>(rest)
            {
                let max_sub_layers_minus1 = (rbsp[0] >> 1) & 0x07;
                if max_sub_layers_minus1 <= 6 {
                    let ptl = rbsp.get(1..13)?;
                    let p0 = *ptl.first()?;
                    let space = match (p0 >> 6) & 0x03 {
                        1 => "A",
                        2 => "B",
                        3 => "C",
                        _ => "",
                    };
                    let tier = if (p0 & 0x20) != 0 { 'H' } else { 'L' };
                    let profile_idc = p0 & 0x1F;
                    let compat_bytes: [u8; 4] = ptl.get(1..5)?.try_into().ok()?;
                    let compat = u32::from_be_bytes(compat_bytes).reverse_bits();
                    let constraint_slice = ptl.get(5..11)?;
                    let mut last_nonzero = 0usize;
                    for (idx, &cb) in constraint_slice.iter().enumerate() {
                        if cb != 0 {
                            last_nonzero = idx;
                        }
                    }
                    let constraints = constraint_slice
                        .get(..=last_nonzero)?
                        .iter()
                        .map(|b| format!("{b:X}"))
                        .collect::<Vec<_>>()
                        .join(".");
                    let level_idc = *ptl.get(11)?;
                    return Some(format!(
                        "hev1.{space}{profile_idc}.{compat:X}.{tier}{level_idc}.{constraints}"
                    ));
                }
            }
        }
        pos = next_pos;
    }
    None
}

fn find_next_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut j = from;
    while j.saturating_add(2) < data.len() {
        if starts_with_3_start_code(data, j) || starts_with_4_start_code(data, j) {
            return Some(j);
        }
        j = j.checked_add(1)?;
    }
    None
}

/// Read an unsigned LEB128 integer obeying AV1 §4.10.5 (`value <= u32::MAX`).
fn read_leb128(data: &[u8], offset: usize) -> Option<(u32, usize)> {
    let mut value: u64 = 0;
    for i in 0..8usize {
        let idx = offset.checked_add(i)?;
        let b = *data.get(idx)?;
        let shift = i.checked_mul(7)?;
        value |= u64::from(b & 0x7F).checked_shl(u32::try_from(shift).ok()?)?;
        if b & 0x80 == 0 {
            let v32 = u32::try_from(value).ok()?;
            return Some((v32, i.checked_add(1)?));
        }
    }
    None
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7usize.checked_sub(self.bit_pos % 8)?;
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
        let base = 1u64.checked_shl(u32::try_from(leading_zeros).ok()?)?;
        Some(val.saturating_add(base.saturating_sub(1)))
    }
}

struct ObuSpan {
    obu_type: u8,
    has_size: bool,
    end: usize,
}

/// Inspect the first OBU at `pos`, returning its type, size-field flag, and end offset.
fn next_obu(tu: &[u8], pos: usize) -> Option<ObuSpan> {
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
    Some(ObuSpan {
        obu_type,
        has_size,
        end: obu_end,
    })
}

enum TuScan<'a> {
    Empty,
    HasSequenceHeader(&'a [u8]),
    ValidWithoutSequenceHeader,
    Malformed,
}

fn scan_av1_temporal_unit(tu: &[u8]) -> TuScan<'_> {
    if tu.is_empty() {
        return TuScan::Empty;
    }
    let mut pos = 0;
    let mut seq: Option<&[u8]> = None;
    while pos < tu.len() {
        let Some(span) = next_obu(tu, pos) else {
            return TuScan::Malformed;
        };
        if span.obu_type == 1 && seq.is_none() {
            seq = tu.get(pos..span.end);
        }
        pos = span.end;
    }
    match seq {
        Some(s) => TuScan::HasSequenceHeader(s),
        None => TuScan::ValidWithoutSequenceHeader,
    }
}

/// Borrowed lookup for `OBU_SEQUENCE_HEADER` inside an AV1 `obu-stream` temporal unit.
pub fn find_av1_sequence_header(tu: &[u8]) -> Option<&[u8]> {
    match scan_av1_temporal_unit(tu) {
        TuScan::HasSequenceHeader(seq) => Some(seq),
        TuScan::Empty | TuScan::ValidWithoutSequenceHeader | TuScan::Malformed => None,
    }
}

/// Owned copy of `OBU_SEQUENCE_HEADER` for caching across keyframes.
pub fn extract_av1_sequence_header(tu: &[u8]) -> Option<Vec<u8>> {
    find_av1_sequence_header(tu).map(<[u8]>::to_vec)
}

/// Ensure an AV1 `obu-stream` temporal unit contains an `OBU_SEQUENCE_HEADER`.
/// Per AV1 §7.5, if the TU begins with `OBU_TEMPORAL_DELIMITER` (type 2), the
/// sequence header is inserted immediately *after* the temporal delimiter.
/// Rejects empty or malformed temporal units and sizeless/trailing-only temporal delimiters.
pub fn ensure_av1_sequence_header(tu: &[u8], seq: &[u8]) -> Option<Vec<u8>> {
    let seq_span = next_obu(seq, 0)?;
    if !seq_span.has_size || seq_span.obu_type != 1 || seq_span.end != seq.len() {
        return None;
    }
    match scan_av1_temporal_unit(tu) {
        TuScan::Empty | TuScan::HasSequenceHeader(_) | TuScan::Malformed => return None,
        TuScan::ValidWithoutSequenceHeader => {}
    }
    let insert_at = if let Some(first) = next_obu(tu, 0)
        && first.obu_type == 2
    {
        if !first.has_size || first.end == tu.len() {
            return None;
        }
        first.end
    } else {
        0
    };
    let prefix = tu.get(..insert_at)?;
    let suffix = tu.get(insert_at..)?;
    let mut out = Vec::with_capacity(tu.len().checked_add(seq.len())?);
    out.extend_from_slice(prefix);
    out.extend_from_slice(seq);
    out.extend_from_slice(suffix);
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Av1Profile {
    Main = 0,
    High = 1,
    Professional = 2,
}

impl Av1Profile {
    const fn from_bits(bits: u64) -> Option<Self> {
        match bits {
            0 => Some(Self::Main),
            1 => Some(Self::High),
            2 => Some(Self::Professional),
            _ => None,
        }
    }

    const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Parse an AV1 `OBU_SEQUENCE_HEADER` inside an `obu-stream` temporal unit and
/// return a WebCodecs codec string such as `av01.0.08M.08`.
pub fn av1_codec_string_from_obu(tu: &[u8]) -> Option<String> {
    let seq_obu = find_av1_sequence_header(tu)?;
    let header = *seq_obu.first()?;
    let has_extension = (header & 0x04) != 0;
    let has_size = (header & 0x02) != 0;
    let mut payload_start = 1usize;
    if has_extension {
        payload_start = payload_start.checked_add(1)?;
    }
    if has_size {
        let (_, consumed) = read_leb128(seq_obu, payload_start)?;
        payload_start = payload_start.checked_add(consumed)?;
    }
    let payload = seq_obu.get(payload_start..)?;
    let mut br = BitReader::new(payload);

    let seq_profile = Av1Profile::from_bits(br.read_bits(3)?)?;
    let _still_picture = br.read_bit()?;
    let reduced_still_picture_header = br.read_bit()?;

    let (seq_level_idx_0, seq_tier_0) = if reduced_still_picture_header == 1 {
        (br.read_bits(5)?, 0u64)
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
            let bdl = usize::try_from(br.read_bits(5)?).ok()?;
            br.skip_bits(42)?;
            bdl
        } else {
            0
        };
        let initial_display_delay_present = br.read_bit()?;
        let operating_points_cnt_minus_1 = br.read_bits(5)?;
        let mut level0 = 8u64;
        let mut tier0 = 0u64;
        for i in 0..=operating_points_cnt_minus_1 {
            let _idc = br.read_bits(12)?;
            let level = br.read_bits(5)?;
            let tier = if level > 7 {
                u64::from(br.read_bit()?)
            } else {
                0
            };
            if decoder_model_info_present == 1 && br.read_bit()? == 1 {
                let n = buffer_delay_length_minus_1.checked_add(1)?;
                br.skip_bits(n.checked_mul(2)?.checked_add(1)?)?;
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
        "av01.{}.{seq_level_idx_0:02}{tier_ch}.{bit_depth:02}",
        seq_profile.as_u8()
    ))
}

fn parse_av1_bit_depth(
    br: &mut BitReader<'_>,
    seq_profile: Av1Profile,
    reduced_still_picture_header: u8,
) -> Option<u8> {
    let frame_width_bits_minus_1 = usize::try_from(br.read_bits(4)?).ok()?;
    let frame_height_bits_minus_1 = usize::try_from(br.read_bits(4)?).ok()?;
    br.skip_bits(frame_width_bits_minus_1.checked_add(1)?)?;
    br.skip_bits(frame_height_bits_minus_1.checked_add(1)?)?;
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
    match seq_profile {
        Av1Profile::Professional if high_bitdepth == 1 => {
            let twelve_bit = br.read_bit()?;
            Some(if twelve_bit == 1 { 12 } else { 10 })
        }
        Av1Profile::Main | Av1Profile::High | Av1Profile::Professional => {
            Some(if high_bitdepth == 1 { 10 } else { 8 })
        }
    }
}

#[cfg(test)]
mod tests;
