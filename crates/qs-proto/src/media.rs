use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use thiserror::Error;

use crate::codec::{AudioCodec, VideoCodec};

pub const MEDIA_MAGIC: u8 = 0x51; // 'Q'
pub const MEDIA_HEADER_LEN: usize = 20;
pub const FLAG_KEYFRAME: u8 = 0x01;

pub const MAX_VIDEO_FRAGS: u16 = 1024;
pub const MAX_AUDIO_FRAGS: u16 = 8;
pub const MAX_PARTIAL_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TOTAL_INFLIGHT_BYTES: usize = 4 * 1024 * 1024;

const MAX_VIDEO_INFLIGHT: usize = 6;
const MAX_AUDIO_INFLIGHT: usize = 4;
const VIDEO_MAX_AGE: Duration = Duration::from_millis(120);
const VIDEO_KEYFRAME_MAX_AGE: Duration = Duration::from_millis(150);
const AUDIO_MAX_AGE: Duration = Duration::from_millis(120);
const VIDEO_MAX_FRAME_LAG: u32 = 3;

/// RFC 1982 modular 32-bit frame sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameSeq(pub u32);

impl FrameSeq {
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    pub const fn wrapping_diff(self, other: Self) -> u32 {
        self.0.wrapping_sub(other.0)
    }

    /// Strict RFC 1982 "newer than"; returns `false` on the exact half-range ambiguity.
    pub const fn is_newer_than(self, other: Self) -> bool {
        let diff = self.0.wrapping_sub(other.0);
        diff > 0 && diff < 0x8000_0000
    }

    /// True if `self == other` or `other` is strictly newer than `self`.
    pub const fn is_older_or_eq(self, other: Self) -> bool {
        self.0 == other.0 || other.is_newer_than(self)
    }

    /// Signed distance when `self` is newer than `other`, else `None`.
    pub const fn distance_after(self, other: Self) -> Option<u32> {
        if self.is_newer_than(other) {
            Some(self.0.wrapping_sub(other.0))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaKind {
    Video = 1,
    Audio = 2,
}

impl MediaKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Video),
            2 => Some(Self::Audio),
            _ => None,
        }
    }

    pub const fn max_frags(self) -> u16 {
        match self {
            Self::Video => MAX_VIDEO_FRAGS,
            Self::Audio => MAX_AUDIO_FRAGS,
        }
    }

    pub fn is_valid_codec_id(self, codec_id: u8) -> bool {
        match self {
            Self::Video => VideoCodec::from_id(codec_id).is_some(),
            Self::Audio => AudioCodec::from_id(codec_id).is_some(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHeader {
    kind: MediaKind,
    flags: u8,
    codec_id: u8,
    frame_id: u32,
    frag_idx: u16,
    frag_count: u16,
    pts_us: u64,
}

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("datagram too short ({0} bytes, need at least {MEDIA_HEADER_LEN})")]
    TooShort(usize),
    #[error("invalid media magic byte 0x{0:02x}")]
    BadMagic(u8),
    #[error("invalid media kind {0}")]
    BadKind(u8),
    #[error("invalid codec id {codec_id} for {kind:?}")]
    BadCodecId { kind: MediaKind, codec_id: u8 },
    #[error("reserved media flags set: 0x{0:02x}")]
    ReservedFlags(u8),
    #[error("invalid fragment index {idx} of {count}")]
    BadFragment { idx: u16, count: u16 },
    #[error("fragment count {count} exceeds limit {limit} for {kind:?}")]
    TooManyFragments {
        kind: MediaKind,
        count: u16,
        limit: u16,
    },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FragmentError {
    #[error("max_datagram_bytes ({0}) must exceed MEDIA_HEADER_LEN ({MEDIA_HEADER_LEN})")]
    MtuTooSmall(usize),
    #[error(
        "frame payload ({0} bytes) exceeds MAX_PARTIAL_FRAME_BYTES ({MAX_PARTIAL_FRAME_BYTES})"
    )]
    PayloadTooLarge(usize),
    #[error("frame requires {needed} fragments, exceeding limit {limit} for {kind:?}")]
    FrameTooLarge {
        kind: MediaKind,
        needed: usize,
        limit: u16,
    },
}

impl MediaHeader {
    pub fn try_new(
        kind: MediaKind,
        flags: u8,
        codec_id: u8,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        pts_us: u64,
    ) -> Result<Self, MediaError> {
        if flags & !FLAG_KEYFRAME != 0 {
            return Err(MediaError::ReservedFlags(flags));
        }
        if !kind.is_valid_codec_id(codec_id) {
            return Err(MediaError::BadCodecId { kind, codec_id });
        }
        if frag_count == 0 || frag_idx >= frag_count {
            return Err(MediaError::BadFragment {
                idx: frag_idx,
                count: frag_count,
            });
        }
        let limit = kind.max_frags();
        if frag_count > limit {
            return Err(MediaError::TooManyFragments {
                kind,
                count: frag_count,
                limit,
            });
        }
        Ok(Self {
            kind,
            flags,
            codec_id,
            frame_id,
            frag_idx,
            frag_count,
            pts_us,
        })
    }

    pub const fn kind(&self) -> MediaKind {
        self.kind
    }

    pub const fn flags(&self) -> u8 {
        self.flags
    }

    pub const fn codec_id(&self) -> u8 {
        self.codec_id
    }

    pub const fn frame_id(&self) -> u32 {
        self.frame_id
    }

    pub const fn frag_idx(&self) -> u16 {
        self.frag_idx
    }

    pub const fn frag_count(&self) -> u16 {
        self.frag_count
    }

    pub const fn pts_us(&self) -> u64 {
        self.pts_us
    }

    pub const fn is_keyframe(&self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }

    pub fn encode(&self, dst: &mut [u8; MEDIA_HEADER_LEN]) {
        dst[0] = MEDIA_MAGIC;
        dst[1] = self.kind as u8;
        dst[2] = self.flags;
        dst[3] = self.codec_id;
        dst[4..8].copy_from_slice(&self.frame_id.to_be_bytes());
        dst[8..10].copy_from_slice(&self.frag_idx.to_be_bytes());
        dst[10..12].copy_from_slice(&self.frag_count.to_be_bytes());
        dst[12..20].copy_from_slice(&self.pts_us.to_be_bytes());
    }

    pub fn decode(src: &[u8]) -> Result<Self, MediaError> {
        if src.len() < MEDIA_HEADER_LEN {
            return Err(MediaError::TooShort(src.len()));
        }
        if src[0] != MEDIA_MAGIC {
            return Err(MediaError::BadMagic(src[0]));
        }
        let kind = MediaKind::from_u8(src[1]).ok_or(MediaError::BadKind(src[1]))?;
        let flags = src[2];
        let codec_id = src[3];
        let frame_id = u32::from_be_bytes(src[4..8].try_into().unwrap());
        let frag_idx = u16::from_be_bytes(src[8..10].try_into().unwrap());
        let frag_count = u16::from_be_bytes(src[10..12].try_into().unwrap());
        let pts_us = u64::from_be_bytes(src[12..20].try_into().unwrap());
        Self::try_new(
            kind, flags, codec_id, frame_id, frag_idx, frag_count, pts_us,
        )
    }
}

/// Split an encoded frame into QUIC datagrams carrying a 20-byte `MediaHeader`.
pub fn fragment_frame(
    kind: MediaKind,
    codec_id: u8,
    is_keyframe: bool,
    frame_id: u32,
    pts_us: u64,
    payload: &[u8],
    max_datagram_bytes: usize,
) -> Result<Vec<Bytes>, FragmentError> {
    if max_datagram_bytes <= MEDIA_HEADER_LEN {
        return Err(FragmentError::MtuTooSmall(max_datagram_bytes));
    }
    if payload.len() > MAX_PARTIAL_FRAME_BYTES {
        return Err(FragmentError::PayloadTooLarge(payload.len()));
    }
    let max_payload = max_datagram_bytes - MEDIA_HEADER_LEN;
    let frag_count_usize = if payload.is_empty() {
        1
    } else {
        payload.len().div_ceil(max_payload)
    };
    let limit = kind.max_frags();
    if frag_count_usize > usize::from(limit) {
        return Err(FragmentError::FrameTooLarge {
            kind,
            needed: frag_count_usize,
            limit,
        });
    }
    let frag_count = frag_count_usize as u16;
    let flags = if is_keyframe { FLAG_KEYFRAME } else { 0 };
    let mut out = Vec::with_capacity(frag_count_usize);
    for frag_idx in 0..frag_count {
        let start = usize::from(frag_idx) * max_payload;
        let end = (start + max_payload).min(payload.len());
        let slice = if payload.is_empty() {
            &[]
        } else {
            &payload[start..end]
        };
        let header = MediaHeader::try_new(
            kind, flags, codec_id, frame_id, frag_idx, frag_count, pts_us,
        )
        .expect("validated fragment parameters");
        let mut hdr_bytes = [0u8; MEDIA_HEADER_LEN];
        header.encode(&mut hdr_bytes);
        let mut buf = BytesMut::with_capacity(MEDIA_HEADER_LEN + slice.len());
        buf.put_slice(&hdr_bytes);
        buf.put_slice(slice);
        out.push(buf.freeze());
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompleteFrame {
    pub kind: MediaKind,
    pub codec_id: u8,
    pub is_keyframe: bool,
    pub frame_id: u32,
    pub pts_us: u64,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReassembleOutcome {
    Incomplete,
    Dropped,
    NeedsKeyframe { dropped_frames: u32 },
    Frame(CompleteFrame),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaStatsWindow {
    pub received_bytes: u64,
    pub received_frags: u64,
    pub expected_frags: u64,
    /// Network-level frame losses (gaps + evicted incomplete frames).
    pub lost_frames: u32,
    /// Complete frames received intact (including decoder-gated deltas).
    pub complete_frames: u32,
    /// Total frames dropped from playback (lost + gated).
    pub dropped_frames: u32,
    pub jitter_ms: u16,
}

impl MediaStatsWindow {
    /// Combined loss estimate in permille (0..=1000), taking the max of
    /// fragment-level loss on finalized frames and whole-frame loss.
    pub fn loss_permille(&self) -> u16 {
        let frag_loss = if self.expected_frags > 0 {
            let lost = self.expected_frags.saturating_sub(self.received_frags);
            ((lost * 1000) / self.expected_frags).min(1000) as u16
        } else {
            0
        };
        let total_frames = u64::from(self.complete_frames) + u64::from(self.lost_frames);
        let frame_loss = (u64::from(self.lost_frames) * 1000)
            .checked_div(total_frames)
            .map_or(0, |v| v.min(1000) as u16);
        frag_loss.max(frame_loss)
    }
}

enum InsertPlan {
    Accept,
    Duplicate,
    Reject,
}

struct PartialFrame {
    codec_id: u8,
    is_keyframe: bool,
    pts_us: u64,
    frag_count: u16,
    frags: BTreeMap<u16, Bytes>,
    total_bytes: usize,
    first_seen: Instant,
}

impl PartialFrame {
    fn new(header: &MediaHeader, now: Instant) -> Self {
        Self {
            codec_id: header.codec_id,
            is_keyframe: header.is_keyframe(),
            pts_us: header.pts_us,
            frag_count: header.frag_count,
            frags: BTreeMap::new(),
            total_bytes: 0,
            first_seen: now,
        }
    }

    fn can_insert(&self, header: &MediaHeader, payload_len: usize) -> InsertPlan {
        if header.frag_count != self.frag_count
            || header.codec_id != self.codec_id
            || header.is_keyframe() != self.is_keyframe
            || header.pts_us != self.pts_us
        {
            return InsertPlan::Reject;
        }
        if self.frags.contains_key(&header.frag_idx) {
            return InsertPlan::Duplicate;
        }
        match self.total_bytes.checked_add(payload_len) {
            Some(next) if next <= MAX_PARTIAL_FRAME_BYTES => InsertPlan::Accept,
            _ => InsertPlan::Reject,
        }
    }

    fn insert_checked(&mut self, idx: u16, payload: Bytes) {
        self.total_bytes += payload.len();
        self.frags.insert(idx, payload);
    }

    fn is_complete(&self) -> bool {
        self.frags.len() == usize::from(self.frag_count)
    }

    fn received_frags(&self) -> u64 {
        self.frags.len() as u64
    }

    fn assemble(self, kind: MediaKind, frame_id: u32) -> CompleteFrame {
        let mut out = BytesMut::with_capacity(self.total_bytes);
        for payload in self.frags.into_values() {
            out.put_slice(&payload);
        }
        CompleteFrame {
            kind,
            codec_id: self.codec_id,
            is_keyframe: self.is_keyframe,
            frame_id,
            pts_us: self.pts_us,
            payload: out.freeze(),
        }
    }
}

const QUARTER_SEQ_RANGE: u32 = 0x4000_0000;
const MAX_GATED_TRACKED: usize = 128;
const MAX_PREACCOUNTED_TRACKED: usize = 128;

/// Returns true iff `a` and `b` lie strictly within a quarter of the 32-bit sequence space.
/// When every pair in a finite set satisfies this bound, RFC 1982 `is_newer_than` is a strict total order.
fn within_quarter_range(a: FrameSeq, b: FrameSeq) -> bool {
    a == b
        || a.distance_after(b).is_some_and(|d| d < QUARTER_SEQ_RANGE)
        || b.distance_after(a).is_some_and(|d| d < QUARTER_SEQ_RANGE)
}

/// Deterministic, bounded loss-tracking watermark obeying RFC 1982 ordering.
/// Guarantees zero double-counting and zero missed gaps across out-of-order
/// partial evictions even when an older keyframe remains buffered.
#[derive(Default)]
struct LossWatermark {
    accounted_up_to: Option<FrameSeq>,
    /// Individually evicted frames ahead of an older buffered frame (bounded by `MAX_PREACCOUNTED_TRACKED`).
    preaccounted: HashSet<FrameSeq>,
    /// Distinct delta frames already dropped while awaiting a keyframe (bounded by `MAX_GATED_TRACKED`).
    gated_dropped: HashSet<FrameSeq>,
}

impl LossWatermark {
    fn reset(&mut self) {
        self.accounted_up_to = None;
        self.preaccounted.clear();
        self.gated_dropped.clear();
    }

    fn has_older_inflight(seq: FrameSeq, inflight: &HashMap<FrameSeq, PartialFrame>) -> bool {
        inflight.keys().any(|&k| k != seq && seq.is_newer_than(k))
    }

    fn drain_up_to(&mut self, bound: FrameSeq) {
        self.preaccounted.retain(|&s| s.is_newer_than(bound));
        self.gated_dropped.retain(|&s| s.is_newer_than(bound));
    }

    /// Record a delta frame dropped while awaiting a keyframe.
    /// Returns `true` only the first time a still-unaccounted frame is recorded
    /// (and never evicts already-counted entries when full, avoiding double-counting).
    fn mark_gated(&mut self, seq: FrameSeq) -> bool {
        if self.accounted_up_to.is_some_and(|w| seq.is_older_or_eq(w)) {
            return false;
        }
        if self.preaccounted.contains(&seq) || self.gated_dropped.contains(&seq) {
            return false;
        }
        if self.gated_dropped.len() >= MAX_GATED_TRACKED {
            return false;
        }
        self.gated_dropped.insert(seq)
    }

    /// Count completely unreceived frames strictly between `accounted_up_to` and `target`,
    /// only advancing when no older frame remains buffered in `inflight`.
    fn account_gaps_before(
        &mut self,
        target: FrameSeq,
        inflight: &HashMap<FrameSeq, PartialFrame>,
    ) -> u32 {
        if Self::has_older_inflight(target, inflight) {
            return 0;
        }
        let Some(mark) = self.accounted_up_to else {
            return 0;
        };
        let Some(dist) = target.distance_after(mark) else {
            return 0;
        };
        let mut newly_lost = 0u32;
        if dist > 1 {
            let already = self
                .preaccounted
                .iter()
                .filter(|&&s| s.is_newer_than(mark) && target.is_newer_than(s))
                .count() as u32;
            let gated = self
                .gated_dropped
                .iter()
                .filter(|&&s| s.is_newer_than(mark) && target.is_newer_than(s))
                .count() as u32;
            let buffered = inflight
                .keys()
                .filter(|&&s| s.is_newer_than(mark) && target.is_newer_than(s))
                .count() as u32;
            newly_lost = (dist - 1)
                .saturating_sub(already)
                .saturating_sub(gated)
                .saturating_sub(buffered);
        }
        let prev = FrameSeq(target.0.wrapping_sub(1));
        if prev.is_newer_than(mark) {
            self.accounted_up_to = Some(prev);
            self.drain_up_to(prev);
        }
        newly_lost
    }

    fn mark_lost(
        &mut self,
        seq: FrameSeq,
        inflight: &HashMap<FrameSeq, PartialFrame>,
        protect_seq: Option<FrameSeq>,
    ) -> u32 {
        if self.accounted_up_to.is_some_and(|w| seq.is_older_or_eq(w)) {
            return 0;
        }
        if self.preaccounted.contains(&seq) || self.gated_dropped.contains(&seq) {
            return 0;
        }
        let protected = protect_seq.is_some_and(|p| p != seq && seq.is_newer_than(p));
        if Self::has_older_inflight(seq, inflight) || protected {
            if self.preaccounted.len() >= MAX_PREACCOUNTED_TRACKED {
                return 0;
            }
            self.preaccounted.insert(seq);
            return 1;
        }
        let gap_lost = self.account_gaps_before(seq, inflight);
        self.accounted_up_to = Some(seq);
        self.drain_up_to(seq);
        gap_lost.saturating_add(1)
    }

    fn mark_complete(&mut self, seq: FrameSeq, inflight: &HashMap<FrameSeq, PartialFrame>) -> u32 {
        let gap_lost = self.account_gaps_before(seq, inflight);
        self.preaccounted.remove(&seq);
        self.gated_dropped.remove(&seq);
        if !Self::has_older_inflight(seq, inflight)
            && self.accounted_up_to.is_none_or(|w| seq.is_newer_than(w))
        {
            self.accounted_up_to = Some(seq);
            self.drain_up_to(seq);
        }
        gap_lost
    }
}

#[derive(Debug, Clone, Copy)]
enum VideoGate {
    AwaitingKeyframe {
        last_emitted: Option<FrameSeq>,
        newest_seen: Option<FrameSeq>,
    },
    Decoding {
        last_emitted: FrameSeq,
        newest_seen: FrameSeq,
    },
}

#[derive(Default)]
struct TrackJitter {
    prev_transit_ms: Option<f64>,
    estimate_ms: f64,
}

impl TrackJitter {
    fn reset(&mut self) {
        self.prev_transit_ms = None;
        self.estimate_ms = 0.0;
    }

    fn observe(&mut self, pts_us: u64, arrival: Instant, epoch: Instant) {
        let arrival_ms = arrival.saturating_duration_since(epoch).as_secs_f64() * 1000.0;
        let pts_ms = pts_us as f64 / 1000.0;
        let transit_ms = arrival_ms - pts_ms;
        if let Some(prev) = self.prev_transit_ms {
            let d = (transit_ms - prev).abs();
            self.estimate_ms += (d - self.estimate_ms) / 16.0;
        }
        self.prev_transit_ms = Some(transit_ms);
    }
}

struct EvictionSummary {
    video_evicted: u32,
}

/// Low-latency datagram reassembler for both video and audio tracks.
pub struct FrameReassembler {
    epoch: Instant,
    video_inflight: HashMap<FrameSeq, PartialFrame>,
    video_gate: VideoGate,
    video_codec_id: Option<u8>,
    video_expected_codec_id: Option<u8>,
    video_codec_since: Option<FrameSeq>,
    video_loss: LossWatermark,

    audio_inflight: HashMap<FrameSeq, PartialFrame>,
    audio_last_emitted: Option<FrameSeq>,
    audio_loss: LossWatermark,

    total_inflight_bytes: usize,
    stats: MediaStatsWindow,
    video_jitter: TrackJitter,
    audio_jitter: TrackJitter,
}

impl Default for FrameReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReassembler {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            video_inflight: HashMap::new(),
            video_gate: VideoGate::AwaitingKeyframe {
                last_emitted: None,
                newest_seen: None,
            },
            video_codec_id: None,
            video_expected_codec_id: None,
            video_codec_since: None,
            video_loss: LossWatermark::default(),
            audio_inflight: HashMap::new(),
            audio_last_emitted: None,
            audio_loss: LossWatermark::default(),
            total_inflight_bytes: 0,
            stats: MediaStatsWindow::default(),
            video_jitter: TrackJitter::default(),
            audio_jitter: TrackJitter::default(),
        }
    }

    /// Set the authoritative expected video codec ID from the reliable control stream.
    pub fn set_expected_video_codec(&mut self, codec_id: u8) {
        if self.video_expected_codec_id != Some(codec_id) {
            self.video_expected_codec_id = Some(codec_id);
            self.video_codec_id = Some(codec_id);
            self.reset_video();
        }
    }

    /// Force the reassembler to wait for a fresh keyframe (e.g. after codec change).
    pub fn reset_video(&mut self) {
        let freed: usize = self.video_inflight.values().map(|p| p.total_bytes).sum();
        self.video_inflight.clear();
        self.total_inflight_bytes = self.total_inflight_bytes.saturating_sub(freed);
        self.video_gate = VideoGate::AwaitingKeyframe {
            last_emitted: None,
            newest_seen: None,
        };
        self.video_codec_since = None;
        self.video_loss.reset();
        self.video_jitter.reset();
    }

    /// Transition video into `AwaitingKeyframe` while preserving sequence, loss, and jitter state.
    /// Useful after downstream queue overflow where resetting telemetry would distort ABR/stats.
    pub fn request_keyframe_resync(&mut self) {
        let (last_emitted, newest_seen) = match self.video_gate {
            VideoGate::AwaitingKeyframe {
                last_emitted,
                newest_seen,
            } => (last_emitted, newest_seen),
            VideoGate::Decoding {
                last_emitted,
                newest_seen,
            } => (Some(last_emitted), Some(newest_seen)),
        };
        self.enter_awaiting_keyframe(last_emitted, newest_seen);
    }

    fn in_video_span(&self, seq: FrameSeq) -> bool {
        let last_emitted = match self.video_gate {
            VideoGate::AwaitingKeyframe { last_emitted, .. } => last_emitted,
            VideoGate::Decoding { last_emitted, .. } => Some(last_emitted),
        };
        self.video_inflight
            .keys()
            .all(|&k| within_quarter_range(seq, k))
            && last_emitted.is_none_or(|w| within_quarter_range(seq, w))
            && self
                .video_loss
                .accounted_up_to
                .is_none_or(|w| within_quarter_range(seq, w))
            && self
                .video_loss
                .preaccounted
                .iter()
                .all(|&k| within_quarter_range(seq, k))
            && self
                .video_loss
                .gated_dropped
                .iter()
                .all(|&k| within_quarter_range(seq, k))
    }

    fn in_audio_span(&self, seq: FrameSeq) -> bool {
        self.audio_inflight
            .keys()
            .all(|&k| within_quarter_range(seq, k))
            && self
                .audio_loss
                .accounted_up_to
                .is_none_or(|w| within_quarter_range(seq, w))
            && self
                .audio_loss
                .preaccounted
                .iter()
                .all(|&k| within_quarter_range(seq, k))
            && self
                .audio_last_emitted
                .is_none_or(|w| within_quarter_range(seq, w))
    }

    pub fn last_good_video_frame_id(&self) -> Option<u32> {
        match self.video_gate {
            VideoGate::AwaitingKeyframe { last_emitted, .. } => last_emitted.map(|s| s.0),
            VideoGate::Decoding { last_emitted, .. } => Some(last_emitted.0),
        }
    }

    pub fn take_stats_window(&mut self) -> MediaStatsWindow {
        let mut s = std::mem::take(&mut self.stats);
        let j = self
            .video_jitter
            .estimate_ms
            .max(self.audio_jitter.estimate_ms);
        s.jitter_ms = j.round().clamp(0.0, u16::MAX as f64) as u16;
        s
    }

    pub fn buffered_bytes(&self) -> usize {
        self.total_inflight_bytes
    }

    pub fn push_datagram(
        &mut self,
        datagram: Bytes,
        now: Instant,
    ) -> Result<ReassembleOutcome, MediaError> {
        let header = MediaHeader::decode(&datagram)?;
        let payload = datagram.slice(MEDIA_HEADER_LEN..);
        self.stats.received_bytes += datagram.len() as u64;

        match header.kind {
            MediaKind::Video => Ok(self.push_video(header, payload, now)),
            MediaKind::Audio => Ok(self.push_audio(header, payload, now)),
        }
    }

    fn oldest_key_except(
        map: &HashMap<FrameSeq, PartialFrame>,
        exclude: Option<FrameSeq>,
    ) -> Option<FrameSeq> {
        let mut oldest: Option<FrameSeq> = None;
        for &k in map.keys() {
            if exclude == Some(k) {
                continue;
            }
            match oldest {
                None => oldest = Some(k),
                Some(cur) if cur.is_newer_than(k) => oldest = Some(k),
                Some(_) => {}
            }
        }
        oldest
    }

    fn oldest_key(map: &HashMap<FrameSeq, PartialFrame>) -> Option<FrameSeq> {
        Self::oldest_key_except(map, None)
    }

    fn sort_seqs(mut seqs: Vec<FrameSeq>) -> Vec<FrameSeq> {
        seqs.sort_by(|a, b| {
            if a == b {
                std::cmp::Ordering::Equal
            } else if b.is_newer_than(*a) {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        });
        seqs
    }

    fn finalize_dropped_video(
        &mut self,
        mut seqs: Vec<FrameSeq>,
        protect_seq: Option<FrameSeq>,
    ) -> u32 {
        seqs = Self::sort_seqs(seqs);
        let mut total_lost = 0u32;
        for seq in seqs {
            if let Some(pf) = self.video_inflight.remove(&seq) {
                self.total_inflight_bytes =
                    self.total_inflight_bytes.saturating_sub(pf.total_bytes);
                self.stats.received_frags += pf.received_frags();
                self.stats.expected_frags += u64::from(pf.frag_count);
                let lost = self
                    .video_loss
                    .mark_lost(seq, &self.video_inflight, protect_seq);
                self.stats.lost_frames += lost;
                self.stats.dropped_frames += lost;
                total_lost += lost;
            }
        }
        total_lost
    }

    fn finalize_dropped_audio(&mut self, mut seqs: Vec<FrameSeq>, protect_seq: Option<FrameSeq>) {
        seqs = Self::sort_seqs(seqs);
        for seq in seqs {
            if let Some(pf) = self.audio_inflight.remove(&seq) {
                self.total_inflight_bytes =
                    self.total_inflight_bytes.saturating_sub(pf.total_bytes);
                self.stats.received_frags += pf.received_frags();
                self.stats.expected_frags += u64::from(pf.frag_count);
                let lost = self
                    .audio_loss
                    .mark_lost(seq, &self.audio_inflight, protect_seq);
                self.stats.lost_frames += lost;
                self.stats.dropped_frames += lost;
            }
        }
    }

    /// Transition video into `AwaitingKeyframe` and immediately purge any dead delta partials.
    /// Returns the number of newly lost/dropped delta partials purged.
    fn enter_awaiting_keyframe(
        &mut self,
        last_emitted: Option<FrameSeq>,
        newest_seen: Option<FrameSeq>,
    ) -> u32 {
        let deltas: Vec<FrameSeq> = self
            .video_inflight
            .iter()
            .filter(|(_, pf)| !pf.is_keyframe)
            .map(|(&seq, _)| seq)
            .collect();
        let purged = self.finalize_dropped_video(deltas, None);
        self.video_gate = VideoGate::AwaitingKeyframe {
            last_emitted,
            newest_seen,
        };
        purged
    }

    fn evict_for_budget(
        &mut self,
        needed: usize,
        keep: FrameSeq,
        keep_video: bool,
    ) -> (bool, EvictionSummary) {
        let mut video_evicted = 0u32;
        while self.total_inflight_bytes.saturating_add(needed) > MAX_TOTAL_INFLIGHT_BYTES {
            let v_old = Self::oldest_key_except(&self.video_inflight, keep_video.then_some(keep));
            let a_old =
                Self::oldest_key_except(&self.audio_inflight, (!keep_video).then_some(keep));
            match (v_old, a_old) {
                (Some(vk), _) => {
                    let protect = keep_video.then_some(keep);
                    video_evicted += self.finalize_dropped_video(vec![vk], protect);
                }
                (None, Some(ak)) => {
                    let protect = (!keep_video).then_some(keep);
                    self.finalize_dropped_audio(vec![ak], protect);
                }
                (None, None) => return (false, EvictionSummary { video_evicted }),
            }
        }
        (true, EvictionSummary { video_evicted })
    }

    fn push_video(
        &mut self,
        header: MediaHeader,
        payload: Bytes,
        now: Instant,
    ) -> ReassembleOutcome {
        let seq = FrameSeq(header.frame_id);
        let is_key = header.is_keyframe();

        // Authoritative control-plane codec filter: reject datagrams for any other codec.
        if let Some(expected) = self.video_expected_codec_id {
            if header.codec_id != expected {
                return ReassembleOutcome::Dropped;
            }
        } else if self.video_codec_id != Some(header.codec_id) {
            let (last_emitted, newest_seen) = match self.video_gate {
                VideoGate::AwaitingKeyframe {
                    last_emitted,
                    newest_seen,
                } => (last_emitted, newest_seen),
                VideoGate::Decoding {
                    last_emitted,
                    newest_seen,
                } => (Some(last_emitted), Some(newest_seen)),
            };
            // Guard against delayed/reordered datagrams from a previous codec resetting state.
            let is_stale_codec = last_emitted.is_some_and(|l| seq.is_older_or_eq(l))
                || self
                    .video_codec_since
                    .is_some_and(|s| seq.is_older_or_eq(s))
                || (!is_key && newest_seen.is_some_and(|n| seq.is_older_or_eq(n)));
            if self.video_codec_id.is_some() && (is_stale_codec || !self.in_video_span(seq)) {
                return ReassembleOutcome::Dropped;
            }
            self.video_codec_id = Some(header.codec_id);
            self.reset_video();
            self.video_codec_since = Some(seq);
        }

        let (last_emitted, newest_seen, awaiting) = match self.video_gate {
            VideoGate::AwaitingKeyframe {
                last_emitted,
                newest_seen,
            } => (last_emitted, newest_seen, true),
            VideoGate::Decoding {
                last_emitted,
                newest_seen,
            } => (Some(last_emitted), Some(newest_seen), false),
        };

        if let Some(last) = last_emitted
            && seq.is_older_or_eq(last)
        {
            return ReassembleOutcome::Dropped;
        }

        // Enforce strict quarter-range circular span so RFC 1982 ordering stays a total order.
        if !self.in_video_span(seq) {
            return ReassembleOutcome::Dropped;
        }

        // While awaiting a keyframe, drop delta frames immediately without buffering,
        // deduplicating dropped_frames per distinct frame while keeping PLI retries active.
        if awaiting && !is_key {
            let newly_dropped = self.video_loss.mark_gated(seq);
            let dropped_frames = if newly_dropped {
                self.stats.dropped_frames += 1;
                1
            } else {
                0
            };
            return ReassembleOutcome::NeedsKeyframe { dropped_frames };
        }

        if !is_key
            && let Some(newest) = newest_seen
            && newest
                .distance_after(seq)
                .is_some_and(|d| d >= VIDEO_MAX_FRAME_LAG)
        {
            return ReassembleOutcome::Dropped;
        }

        // Pure pre-flight eligibility check BEFORE mutating newest_seen, jitter, or evicting!
        if payload.len() > MAX_PARTIAL_FRAME_BYTES {
            return ReassembleOutcome::Dropped;
        }
        let is_new_frame = if let Some(existing) = self.video_inflight.get(&seq) {
            match existing.can_insert(&header, payload.len()) {
                InsertPlan::Accept => false,
                InsertPlan::Duplicate | InsertPlan::Reject => return ReassembleOutcome::Dropped,
            }
        } else {
            true
        };

        let updated_newest = match newest_seen {
            Some(n) if seq.is_newer_than(n) => seq,
            Some(n) => n,
            None => seq,
        };
        self.video_gate = match self.video_gate {
            VideoGate::AwaitingKeyframe { last_emitted, .. } => VideoGate::AwaitingKeyframe {
                last_emitted,
                newest_seen: Some(updated_newest),
            },
            VideoGate::Decoding { last_emitted, .. } => VideoGate::Decoding {
                last_emitted,
                newest_seen: updated_newest,
            },
        };

        // Evict expired/lagged partials in deterministic RFC 1982 order.
        let expired: Vec<FrameSeq> = self
            .video_inflight
            .iter()
            .filter(|&(fid, pf)| {
                if *fid == seq {
                    return false;
                }
                let max_age = if pf.is_keyframe {
                    VIDEO_KEYFRAME_MAX_AGE
                } else {
                    VIDEO_MAX_AGE
                };
                if now.saturating_duration_since(pf.first_seen) > max_age {
                    return true;
                }
                !pf.is_keyframe
                    && updated_newest
                        .distance_after(*fid)
                        .is_some_and(|d| d >= VIDEO_MAX_FRAME_LAG)
            })
            .map(|(fid, _)| *fid)
            .collect();
        let mut evicted_dropped = self.finalize_dropped_video(expired, Some(seq));

        while self.video_inflight.len() >= MAX_VIDEO_INFLIGHT && is_new_frame {
            if let Some(oldest) = Self::oldest_key(&self.video_inflight) {
                evicted_dropped += self.finalize_dropped_video(vec![oldest], Some(seq));
            } else {
                break;
            }
        }

        let (fits, summary) = self.evict_for_budget(payload.len(), seq, true);
        evicted_dropped += summary.video_evicted;
        if !fits {
            if evicted_dropped > 0 && !(awaiting && is_key) {
                let purged = self.enter_awaiting_keyframe(last_emitted, Some(updated_newest));
                return ReassembleOutcome::NeedsKeyframe {
                    dropped_frames: evicted_dropped.saturating_add(purged),
                };
            }
            return ReassembleOutcome::Dropped;
        }

        if is_new_frame {
            self.video_jitter.observe(header.pts_us, now, self.epoch);
            self.video_inflight
                .insert(seq, PartialFrame::new(&header, now));
        }

        let entry = self.video_inflight.get_mut(&seq).unwrap();
        self.total_inflight_bytes += payload.len();
        entry.insert_checked(header.frag_idx, payload);

        if !entry.is_complete() {
            if evicted_dropped > 0 && !(awaiting && is_key) {
                let purged = self.enter_awaiting_keyframe(last_emitted, Some(updated_newest));
                return ReassembleOutcome::NeedsKeyframe {
                    dropped_frames: evicted_dropped.saturating_add(purged),
                };
            }
            return ReassembleOutcome::Incomplete;
        }

        let pf = self.video_inflight.remove(&seq).unwrap();
        self.total_inflight_bytes = self.total_inflight_bytes.saturating_sub(pf.total_bytes);
        self.stats.received_frags += pf.received_frags();
        self.stats.expected_frags += u64::from(pf.frag_count);
        self.stats.complete_frames += 1;

        if pf.is_keyframe {
            let older: Vec<FrameSeq> = self
                .video_inflight
                .keys()
                .copied()
                .filter(|k| seq.is_newer_than(*k))
                .collect();
            self.finalize_dropped_video(older, None);
            let gap_lost = self.video_loss.mark_complete(seq, &self.video_inflight);
            self.stats.lost_frames += gap_lost;
            self.stats.dropped_frames += gap_lost;

            let mut anchor_newest = seq;
            for &k in self.video_inflight.keys() {
                if k.is_newer_than(anchor_newest) {
                    anchor_newest = k;
                }
            }
            self.video_gate = VideoGate::Decoding {
                last_emitted: seq,
                newest_seen: anchor_newest,
            };
            return ReassembleOutcome::Frame(pf.assemble(MediaKind::Video, seq.0));
        }

        if let Some(last) = last_emitted
            && seq != last.next()
        {
            let older: Vec<FrameSeq> = self
                .video_inflight
                .keys()
                .copied()
                .filter(|k| seq.is_newer_than(*k))
                .collect();
            let older_lost = self.finalize_dropped_video(older, None);
            let gap_lost = self.video_loss.mark_complete(seq, &self.video_inflight);
            self.stats.lost_frames += gap_lost;
            self.stats.dropped_frames += gap_lost + 1;
            // Enter awaiting keyframe and purge unplayable newer delta partials immediately.
            let purged = self.enter_awaiting_keyframe(Some(last), Some(updated_newest));
            return ReassembleOutcome::NeedsKeyframe {
                dropped_frames: evicted_dropped
                    .saturating_add(older_lost)
                    .saturating_add(gap_lost)
                    .saturating_add(purged)
                    .saturating_add(1),
            };
        }

        let gap_lost = self.video_loss.mark_complete(seq, &self.video_inflight);
        self.stats.lost_frames += gap_lost;
        self.stats.dropped_frames += gap_lost;
        self.video_gate = VideoGate::Decoding {
            last_emitted: seq,
            newest_seen: updated_newest,
        };
        ReassembleOutcome::Frame(pf.assemble(MediaKind::Video, seq.0))
    }

    fn push_audio(
        &mut self,
        header: MediaHeader,
        payload: Bytes,
        now: Instant,
    ) -> ReassembleOutcome {
        let seq = FrameSeq(header.frame_id);
        if let Some(last) = self.audio_last_emitted
            && seq.is_older_or_eq(last)
        {
            return ReassembleOutcome::Dropped;
        }
        if !self.in_audio_span(seq) {
            return ReassembleOutcome::Dropped;
        }

        // Fast path: single-fragment Opus frame.
        if header.frag_count == 1 {
            // Preserve frag_count consistency invariant if a partial already exists for `seq`.
            if self.audio_inflight.contains_key(&seq) {
                return ReassembleOutcome::Dropped;
            }
            let expired: Vec<FrameSeq> = self
                .audio_inflight
                .iter()
                .filter(|&(fid, pf)| {
                    seq.is_newer_than(*fid)
                        || now.saturating_duration_since(pf.first_seen) > AUDIO_MAX_AGE
                })
                .map(|(fid, _)| *fid)
                .collect();
            self.finalize_dropped_audio(expired, Some(seq));

            let gap_lost = self.audio_loss.mark_complete(seq, &self.audio_inflight);
            self.stats.lost_frames += gap_lost;
            self.stats.dropped_frames += gap_lost;
            self.audio_jitter.observe(header.pts_us, now, self.epoch);
            self.stats.received_frags += 1;
            self.stats.expected_frags += 1;
            self.stats.complete_frames += 1;
            self.audio_last_emitted = Some(seq);
            return ReassembleOutcome::Frame(CompleteFrame {
                kind: MediaKind::Audio,
                codec_id: header.codec_id,
                is_keyframe: true,
                frame_id: seq.0,
                pts_us: header.pts_us,
                payload,
            });
        }

        // Pure pre-flight validation BEFORE mutating jitter or evicting valid frames.
        if payload.len() > MAX_PARTIAL_FRAME_BYTES {
            return ReassembleOutcome::Dropped;
        }
        let is_new_frame = if let Some(existing) = self.audio_inflight.get(&seq) {
            match existing.can_insert(&header, payload.len()) {
                InsertPlan::Accept => false,
                InsertPlan::Duplicate | InsertPlan::Reject => return ReassembleOutcome::Dropped,
            }
        } else {
            true
        };

        let expired: Vec<FrameSeq> = self
            .audio_inflight
            .iter()
            .filter(|&(fid, pf)| {
                *fid != seq && now.saturating_duration_since(pf.first_seen) > AUDIO_MAX_AGE
            })
            .map(|(fid, _)| *fid)
            .collect();
        self.finalize_dropped_audio(expired, Some(seq));

        while self.audio_inflight.len() >= MAX_AUDIO_INFLIGHT && is_new_frame {
            if let Some(oldest) = Self::oldest_key(&self.audio_inflight) {
                self.finalize_dropped_audio(vec![oldest], Some(seq));
            } else {
                break;
            }
        }

        let (fits, summary) = self.evict_for_budget(payload.len(), seq, false);
        if summary.video_evicted > 0 {
            self.request_keyframe_resync();
        }
        if !fits {
            return ReassembleOutcome::Dropped;
        }

        if is_new_frame {
            self.audio_jitter.observe(header.pts_us, now, self.epoch);
            self.audio_inflight
                .insert(seq, PartialFrame::new(&header, now));
        }

        let entry = self.audio_inflight.get_mut(&seq).unwrap();
        self.total_inflight_bytes += payload.len();
        entry.insert_checked(header.frag_idx, payload);

        if !entry.is_complete() {
            return ReassembleOutcome::Incomplete;
        }

        let pf = self.audio_inflight.remove(&seq).unwrap();
        self.total_inflight_bytes = self.total_inflight_bytes.saturating_sub(pf.total_bytes);
        self.stats.received_frags += pf.received_frags();
        self.stats.expected_frags += u64::from(pf.frag_count);
        self.stats.complete_frames += 1;
        let older: Vec<FrameSeq> = self
            .audio_inflight
            .keys()
            .copied()
            .filter(|k| seq.is_newer_than(*k))
            .collect();
        self.finalize_dropped_audio(older, None);
        let gap_lost = self.audio_loss.mark_complete(seq, &self.audio_inflight);
        self.stats.lost_frames += gap_lost;
        self.stats.dropped_frames += gap_lost;
        self.audio_last_emitted = Some(seq);
        ReassembleOutcome::Frame(pf.assemble(MediaKind::Audio, seq.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RawDgSpec<'a> {
        kind: MediaKind,
        flags: u8,
        codec_id: u8,
        frame_id: u32,
        frag_idx: u16,
        frag_count: u16,
        pts_us: u64,
        payload: &'a [u8],
    }

    fn raw_dg(spec: RawDgSpec<'_>) -> Bytes {
        let mut buf = BytesMut::with_capacity(MEDIA_HEADER_LEN + spec.payload.len());
        buf.put_u8(MEDIA_MAGIC);
        buf.put_u8(spec.kind as u8);
        buf.put_u8(spec.flags);
        buf.put_u8(spec.codec_id);
        buf.put_u32(spec.frame_id);
        buf.put_u16(spec.frag_idx);
        buf.put_u16(spec.frag_count);
        buf.put_u64(spec.pts_us);
        buf.put_slice(spec.payload);
        buf.freeze()
    }

    #[test]
    fn header_roundtrip_and_strict_validation() {
        let h = MediaHeader::try_new(MediaKind::Video, FLAG_KEYFRAME, 1, 42, 2, 5, 123_456_789)
            .unwrap();
        let mut buf = [0u8; MEDIA_HEADER_LEN];
        h.encode(&mut buf);
        assert_eq!(MediaHeader::decode(&buf).unwrap(), h);

        assert!(matches!(
            MediaHeader::try_new(MediaKind::Video, 0x02, 1, 1, 0, 1, 0),
            Err(MediaError::ReservedFlags(0x02))
        ));
        assert!(matches!(
            MediaHeader::try_new(MediaKind::Video, 0, 99, 1, 0, 1, 0),
            Err(MediaError::BadCodecId { codec_id: 99, .. })
        ));
        assert!(matches!(
            MediaHeader::try_new(MediaKind::Video, 0, 1, 1, 0, 0, 0),
            Err(MediaError::BadFragment { .. })
        ));
        assert!(matches!(
            MediaHeader::try_new(MediaKind::Audio, 0, 1, 1, 0, MAX_AUDIO_FRAGS + 1, 0),
            Err(MediaError::TooManyFragments { .. })
        ));
        assert!(matches!(
            MediaHeader::decode(&[0u8; 5]),
            Err(MediaError::TooShort(5))
        ));
    }

    #[test]
    fn fragment_frame_respects_mtu_and_limits() {
        assert_eq!(
            fragment_frame(MediaKind::Video, 1, true, 1, 0, &[1, 2], 0),
            Err(FragmentError::MtuTooSmall(0))
        );
        assert_eq!(
            fragment_frame(MediaKind::Video, 1, true, 1, 0, &[1, 2], MEDIA_HEADER_LEN),
            Err(FragmentError::MtuTooSmall(MEDIA_HEADER_LEN))
        );
        let too_big = vec![0u8; MAX_PARTIAL_FRAME_BYTES + 1];
        assert_eq!(
            fragment_frame(MediaKind::Video, 1, true, 1, 0, &too_big, 3000),
            Err(FragmentError::PayloadTooLarge(MAX_PARTIAL_FRAME_BYTES + 1))
        );
        let small = fragment_frame(MediaKind::Video, 1, true, 1, 0, &[0xAA; 50], 40).unwrap();
        assert_eq!(small.len(), 3);
        assert!(small.iter().all(|d| d.len() <= 40));

        let big_audio = vec![0u8; 2000];
        assert!(matches!(
            fragment_frame(MediaKind::Audio, 1, true, 1, 0, &big_audio, 200),
            Err(FragmentError::FrameTooLarge {
                kind: MediaKind::Audio,
                ..
            })
        ));
    }

    #[test]
    fn rejects_stale_codec_datagram_and_audio_fast_path_collision() {
        let mut r = FrameReassembler::new();
        let now = Instant::now();
        // Switch to H.264 at frame 100.
        r.set_expected_video_codec(VideoCodec::H264.id());
        let h264_k = fragment_frame(
            MediaKind::Video,
            VideoCodec::H264.id(),
            true,
            100,
            1000,
            &[1],
            1200,
        )
        .unwrap();
        assert!(matches!(
            r.push_datagram(h264_k[0].clone(), now).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        // Delayed AV1 keyframe 99 must be dropped without resetting H.264 state.
        let av1_k = fragment_frame(
            MediaKind::Video,
            VideoCodec::Av1.id(),
            true,
            99,
            500,
            &[2],
            1200,
        )
        .unwrap();
        assert_eq!(
            r.push_datagram(av1_k[0].clone(), now).unwrap(),
            ReassembleOutcome::Dropped
        );
        assert_eq!(r.last_good_video_frame_id(), Some(100));

        // Audio fast-path collision drops conflicting single-frag packet.
        let a_part = raw_dg(RawDgSpec {
            kind: MediaKind::Audio,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 5,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 0,
            payload: &[1, 2],
        });
        let a_single = raw_dg(RawDgSpec {
            kind: MediaKind::Audio,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 5,
            frag_idx: 0,
            frag_count: 1,
            pts_us: 0,
            payload: &[3, 4],
        });
        assert_eq!(
            r.push_datagram(a_part, now).unwrap(),
            ReassembleOutcome::Incomplete
        );
        assert_eq!(
            r.push_datagram(a_single, now).unwrap(),
            ReassembleOutcome::Dropped
        );
    }

    #[test]
    fn deterministic_eviction_whole_frame_gaps_and_audio_gap_accounting() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        // Keyframe 1 completes.
        let k1 = fragment_frame(MediaKind::Video, 1, true, 1, 0, &[1], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(k1[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        // Frames 2, 3, 4 lost completely; keyframe 5 arrives -> 3 lost frames accounted!
        let k5 = fragment_frame(MediaKind::Video, 1, true, 5, 66_666, &[5], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(k5[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        let w = r.take_stats_window();
        assert_eq!(w.lost_frames, 3);
        assert_eq!(w.loss_permille(), 600);

        // Single-fragment audio gap: frame 1 then frame 4 -> 2 lost frames.
        let a1 = fragment_frame(MediaKind::Audio, 1, true, 1, 0, &[10], 1200).unwrap();
        let a4 = fragment_frame(MediaKind::Audio, 1, true, 4, 60_000, &[40], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(a1[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        assert!(matches!(
            r.push_datagram(a4[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        let wa = r.take_stats_window();
        assert_eq!(wa.lost_frames, 2);
        assert_eq!(wa.complete_frames, 2);
    }

    #[test]
    fn gap_transition_purges_delta_partials_immediately_and_rejects_bad_before_evict() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        let k1 = fragment_frame(MediaKind::Video, 1, true, 1, 0, &[1], 1200).unwrap();
        r.push_datagram(k1[0].clone(), t0).unwrap();

        // Start partial delta frame 4 (skipping 2 and 3).
        let d4_0 = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: 0,
            codec_id: 1,
            frame_id: 4,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 50_000,
            payload: &[1, 2],
        });
        assert_eq!(
            r.push_datagram(d4_0, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        // Oversized mismatch fragment must not evict d4.
        let d4_bad = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: 0,
            codec_id: 1,
            frame_id: 4,
            frag_idx: 1,
            frag_count: 2,
            pts_us: 99_999,
            payload: &[9, 9],
        });
        assert_eq!(
            r.push_datagram(d4_bad, t0).unwrap(),
            ReassembleOutcome::Dropped
        );
        assert!(r.buffered_bytes() > 0);

        // Complete frame 3 (gap from 1: frame 2 lost) -> enters AwaitingKeyframe and purges delta 4!
        let d3 = fragment_frame(MediaKind::Video, 1, false, 3, 33_333, &[3], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(d3[0].clone(), t0).unwrap(),
            ReassembleOutcome::NeedsKeyframe { .. }
        ));
        assert_eq!(r.buffered_bytes(), 0);

        // Delayed frame 2 arriving after frame 3 was already marked complete must not double-count.
        let d2 = fragment_frame(MediaKind::Video, 1, false, 2, 16_666, &[2], 1200).unwrap();
        assert_eq!(
            r.push_datagram(d2[0].clone(), t0).unwrap(),
            ReassembleOutcome::NeedsKeyframe { dropped_frames: 0 }
        );

        // Recovery keyframe 4 must NOT double-count frame 3 as lost or dropped.
        let k4 = fragment_frame(MediaKind::Video, 1, true, 4, 50_000, &[4], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(k4[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == 4
        ));
        let w = r.take_stats_window();
        assert_eq!(w.complete_frames, 3); // k1, d3, k4
        // d4 partial was evicted (lost=1, dropped=1) and frame 2 was missing before d3 (lost=1, dropped=1),
        // plus d3 itself was dropped (dropped=1). Recovery keyframe 4 adds 0 lost.
        assert_eq!(w.lost_frames, 2);
        assert_eq!(w.dropped_frames, 3);
        assert_eq!(w.loss_permille(), 400); // 2 / (3 + 2) * 1000
    }

    #[test]
    fn gated_deltas_deduplicate_per_frame_and_exclude_from_gap_lost() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        let k1 = fragment_frame(MediaKind::Video, 1, true, 1, 0, &[1], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(k1[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        // Skip frame 2, send frame 3 -> enters AwaitingKeyframe (complete=2, lost=1, dropped=2).
        let d3 = fragment_frame(MediaKind::Video, 1, false, 3, 33_333, &[3], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(d3[0].clone(), t0).unwrap(),
            ReassembleOutcome::NeedsKeyframe { .. }
        ));
        // Multi-fragment gated delta 4 (3 frags) and 5 (2 frags): count once per frame!
        let d4 =
            fragment_frame(MediaKind::Video, 1, false, 4, 50_000, &[0x44; 2500], 1020).unwrap();
        assert_eq!(d4.len(), 3);
        assert_eq!(
            r.push_datagram(d4[0].clone(), t0).unwrap(),
            ReassembleOutcome::NeedsKeyframe { dropped_frames: 1 }
        );
        for f in &d4[1..] {
            assert_eq!(
                r.push_datagram(f.clone(), t0).unwrap(),
                ReassembleOutcome::NeedsKeyframe { dropped_frames: 0 }
            );
        }
        let d5 =
            fragment_frame(MediaKind::Video, 1, false, 5, 66_666, &[0x55; 1500], 1020).unwrap();
        assert_eq!(d5.len(), 2);
        assert_eq!(
            r.push_datagram(d5[0].clone(), t0).unwrap(),
            ReassembleOutcome::NeedsKeyframe { dropped_frames: 1 }
        );
        assert_eq!(
            r.push_datagram(d5[1].clone(), t0).unwrap(),
            ReassembleOutcome::NeedsKeyframe { dropped_frames: 0 }
        );
        // Recovery keyframe 6: frames 4 & 5 arrived gated, so they must not be counted as lost.
        let k6 = fragment_frame(MediaKind::Video, 1, true, 6, 83_333, &[6], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(k6[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == 6
        ));
        let w = r.take_stats_window();
        assert_eq!(w.complete_frames, 3); // k1, d3, k6
        assert_eq!(w.lost_frames, 1); // only frame 2
        assert_eq!(w.dropped_frames, 4); // frame 2 lost + d3 + d4 + d5
        assert_eq!(w.loss_permille(), 250); // 1 / (3 + 1) * 1000
    }

    #[test]
    fn quarter_range_span_guard_rejects_ambiguous_sequences_and_resync_preserves_stats() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        // Start partial keyframe at 0.
        let p0 = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 0,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 0,
            payload: &[1, 2],
        });
        assert_eq!(
            r.push_datagram(p0, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        // Half-range and beyond-quarter-range candidates relative to {0} must be rejected.
        for bad_seq in [0x8000_0000u32, 0x7000_0000u32, 0x4000_0000u32] {
            let bad = raw_dg(RawDgSpec {
                kind: MediaKind::Video,
                flags: FLAG_KEYFRAME,
                codec_id: 1,
                frame_id: bad_seq,
                frag_idx: 0,
                frag_count: 2,
                pts_us: 0,
                payload: &[3, 4],
            });
            assert_eq!(
                r.push_datagram(bad, t0).unwrap(),
                ReassembleOutcome::Dropped
            );
        }
        // A valid wraparound frame behind 0 (distance 0x2000_0000) is accepted...
        let p_wrap = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 0xE000_0000,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 0,
            payload: &[3, 4],
        });
        assert_eq!(
            r.push_datagram(p_wrap, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        // ...and now a candidate within quarter-range of 0 (0x2000_0000) but >= quarter-range
        // from 0xE000_0000 (distance 0x4000_0000) must be rejected so total order holds.
        let p_span = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 0x2000_0000,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 0,
            payload: &[5, 6],
        });
        assert_eq!(
            r.push_datagram(p_span, t0).unwrap(),
            ReassembleOutcome::Dropped
        );
        // Complete audio frame 10, then reject out-of-range fast-path audio frame.
        let a10 = fragment_frame(MediaKind::Audio, 1, true, 10, 0, &[1], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(a10[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        let a_far = fragment_frame(MediaKind::Audio, 1, true, 0x5000_0000, 0, &[2], 1200).unwrap();
        assert_eq!(
            r.push_datagram(a_far[0].clone(), t0).unwrap(),
            ReassembleOutcome::Dropped
        );

        // request_keyframe_resync preserves last_good_video_frame_id and jitter while purging deltas.
        let mut r2 = FrameReassembler::new();
        let k1 = fragment_frame(MediaKind::Video, 1, true, 1, 0, &[1], 1200).unwrap();
        r2.push_datagram(k1[0].clone(), t0).unwrap();
        let d2 = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: 0,
            codec_id: 1,
            frame_id: 2,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 16_666,
            payload: &[1, 2],
        });
        assert_eq!(
            r2.push_datagram(d2, t0 + Duration::from_millis(25))
                .unwrap(),
            ReassembleOutcome::Incomplete
        );
        assert!(r2.buffered_bytes() > 0);
        r2.request_keyframe_resync();
        assert_eq!(r2.buffered_bytes(), 0);
        assert_eq!(r2.last_good_video_frame_id(), Some(1));
        let d3 = fragment_frame(MediaKind::Video, 1, false, 3, 33_333, &[3], 1200).unwrap();
        assert!(matches!(
            r2.push_datagram(d3[0].clone(), t0 + Duration::from_millis(40))
                .unwrap(),
            ReassembleOutcome::NeedsKeyframe { .. }
        ));
        let w2 = r2.take_stats_window();
        assert!(w2.lost_frames >= 1);
    }

    #[test]
    fn audio_multifrag_purges_older_and_expiry_does_not_skip_arriving_frame() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        // Start audio frame 1 (complete).
        let a1 = fragment_frame(MediaKind::Audio, 1, true, 1, 0, &[1], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(a1[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        // Partial multi-frag audio frame 10 left buffered.
        let a10_0 = raw_dg(RawDgSpec {
            kind: MediaKind::Audio,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 10,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 180_000,
            payload: &[10, 0],
        });
        assert_eq!(
            r.push_datagram(a10_0, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        // Complete multi-frag audio frame 12 -> must purge partial 10 immediately.
        let a12_0 = raw_dg(RawDgSpec {
            kind: MediaKind::Audio,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 12,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 220_000,
            payload: &[12, 0],
        });
        let a12_1 = raw_dg(RawDgSpec {
            kind: MediaKind::Audio,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 12,
            frag_idx: 1,
            frag_count: 2,
            pts_us: 220_000,
            payload: &[12, 1],
        });
        assert_eq!(
            r.push_datagram(a12_0, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        assert!(matches!(
            r.push_datagram(a12_1, t0).unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == 12
        ));
        assert_eq!(r.buffered_bytes(), 0);
        // Frame 13 must NOT count already-completed frame 12 as lost.
        let a13 = fragment_frame(MediaKind::Audio, 1, true, 13, 240_000, &[13], 1200).unwrap();
        assert!(matches!(
            r.push_datagram(a13[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == 13
        ));
        let w = r.take_stats_window();
        assert_eq!(w.complete_frames, 3); // 1, 12, 13
        assert_eq!(w.lost_frames, 10); // 2..=11

        // PROTO-2: expiring partial 15 while older single-frag 12 arrives must not lose 12.
        let mut r2 = FrameReassembler::new();
        let b1 = fragment_frame(MediaKind::Audio, 1, true, 1, 0, &[1], 1200).unwrap();
        r2.push_datagram(b1[0].clone(), t0).unwrap();
        let b15 = raw_dg(RawDgSpec {
            kind: MediaKind::Audio,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 15,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 280_000,
            payload: &[15],
        });
        assert_eq!(
            r2.push_datagram(b15, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        let b12 = fragment_frame(MediaKind::Audio, 1, true, 12, 220_000, &[12], 1200).unwrap();
        assert!(matches!(
            r2.push_datagram(b12[0].clone(), t0 + Duration::from_millis(200))
                .unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == 12
        ));
        let w2 = r2.take_stats_window();
        assert_eq!(w2.complete_frames, 2); // 1 and 12
        // 2..=11 (10 missing) + 15 preaccounted (1) = 11 lost (12 is NOT lost).
        assert_eq!(w2.lost_frames, 11);
    }

    #[test]
    fn unanchored_codec_switch_rejects_out_of_span_and_gap_reports_purged_deltas() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        // No set_expected_video_codec; emit AV1 keyframe 1.
        let k1 = fragment_frame(
            MediaKind::Video,
            VideoCodec::Av1.id(),
            true,
            1,
            0,
            &[1],
            1200,
        )
        .unwrap();
        assert!(matches!(
            r.push_datagram(k1[0].clone(), t0).unwrap(),
            ReassembleOutcome::Frame(_)
        ));
        // Half-range H.264 datagram must NOT reset AV1 state.
        let bad_codec = fragment_frame(
            MediaKind::Video,
            VideoCodec::H264.id(),
            true,
            1u32.wrapping_add(0x8000_0000),
            true as u64,
            &[2],
            1200,
        )
        .unwrap();
        assert_eq!(
            r.push_datagram(bad_codec[0].clone(), t0).unwrap(),
            ReassembleOutcome::Dropped
        );
        assert_eq!(r.last_good_video_frame_id(), Some(1));

        // PROTO-5: gap delta 3 purging partial delta 4 must include purged count in NeedsKeyframe.
        let d4 = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: 0,
            codec_id: VideoCodec::Av1.id(),
            frame_id: 4,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 50_000,
            payload: &[4],
        });
        assert_eq!(
            r.push_datagram(d4, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        let d3 = fragment_frame(
            MediaKind::Video,
            VideoCodec::Av1.id(),
            false,
            3,
            33_333,
            &[3],
            1200,
        )
        .unwrap();
        let out = r.push_datagram(d3[0].clone(), t0).unwrap();
        // frame 2 lost (1) + d3 dropped (1) + purged partial d4 (1) = 3.
        assert_eq!(out, ReassembleOutcome::NeedsKeyframe { dropped_frames: 3 });
    }

    #[test]
    fn sparse_reassembler_rejects_excess_frag_count_and_bounds_memory() {
        let mut r = FrameReassembler::new();
        let now = Instant::now();
        let bomb = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 1,
            frag_idx: 0,
            frag_count: u16::MAX,
            pts_us: 0,
            payload: &[],
        });
        assert!(matches!(
            r.push_datagram(bomb, now),
            Err(MediaError::TooManyFragments { .. })
        ));
        assert_eq!(r.buffered_bytes(), 0);
    }

    #[test]
    fn multi_fragment_keyframe_survives_deltas_and_wraparound_works() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        let key_seq = u32::MAX - 1;
        let k_frags =
            fragment_frame(MediaKind::Video, 1, true, key_seq, 0, &[0xCD; 3000], 1020).unwrap();
        r.push_datagram(k_frags[0].clone(), t0).unwrap();

        for offset in 1..=5u32 {
            let d = fragment_frame(
                MediaKind::Video,
                1,
                false,
                key_seq.wrapping_add(offset),
                offset as u64 * 16_666,
                &[1],
                1200,
            )
            .unwrap();
            assert!(matches!(
                r.push_datagram(d[0].clone(), t0).unwrap(),
                ReassembleOutcome::NeedsKeyframe { .. }
            ));
        }

        for f in &k_frags[1..k_frags.len() - 1] {
            assert_eq!(
                r.push_datagram(f.clone(), t0).unwrap(),
                ReassembleOutcome::Incomplete
            );
        }
        assert!(matches!(
            r.push_datagram(k_frags.last().unwrap().clone(), t0).unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == key_seq
        ));

        for offset in 1..=3u32 {
            let fid = key_seq.wrapping_add(offset);
            let d = fragment_frame(
                MediaKind::Video,
                1,
                false,
                fid,
                offset as u64 * 16_666,
                &[2],
                1200,
            )
            .unwrap();
            assert!(matches!(
                r.push_datagram(d[0].clone(), t0).unwrap(),
                ReassembleOutcome::Frame(f) if f.frame_id == fid
            ));
        }
    }

    #[test]
    fn jitter_ignores_inter_fragment_bursts_and_track_interleaving() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        for i in 0..5u32 {
            let v_t = t0 + Duration::from_micros(u64::from(i) * 16_666);
            let v_frags = fragment_frame(
                MediaKind::Video,
                1,
                i == 0,
                i + 1,
                u64::from(i) * 16_666,
                &[0x11; 3500],
                1020,
            )
            .unwrap();
            for f in v_frags {
                let _ = r.push_datagram(f, v_t).unwrap();
            }
            let a_t = t0 + Duration::from_millis(u64::from(i) * 20);
            let a_frag = fragment_frame(
                MediaKind::Audio,
                1,
                true,
                i + 1,
                u64::from(i) * 20_000,
                &[0x22; 120],
                1200,
            )
            .unwrap();
            let _ = r.push_datagram(a_frag[0].clone(), a_t).unwrap();
        }
        assert_eq!(r.take_stats_window().jitter_ms, 0);
    }

    #[test]
    fn evict_for_budget_evicts_newer_partials_instead_of_dropping_oldest_keep() {
        let mut r = FrameReassembler::new();
        let t0 = Instant::now();
        // Start oldest keyframe 5 (2 fragments of 1 MiB each).
        let big_frag = vec![0xAAu8; 1024 * 1024];
        let k5_0 = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 5,
            frag_idx: 0,
            frag_count: 2,
            pts_us: 0,
            payload: &big_frag,
        });
        assert_eq!(
            r.push_datagram(k5_0, t0).unwrap(),
            ReassembleOutcome::Incomplete
        );
        // Fill remaining budget with newer keyframe partials 6, 7, 8 (1 MiB each -> 4 MiB total).
        for fid in 6..=8u32 {
            let kf = raw_dg(RawDgSpec {
                kind: MediaKind::Video,
                flags: FLAG_KEYFRAME,
                codec_id: 1,
                frame_id: fid,
                frag_idx: 0,
                frag_count: 2,
                pts_us: u64::from(fid) * 16_666,
                payload: &big_frag,
            });
            assert_eq!(
                r.push_datagram(kf, t0).unwrap(),
                ReassembleOutcome::Incomplete
            );
        }
        // Completing oldest keyframe 5 must evict newer partial 6 (not drop 5!).
        let k5_1 = raw_dg(RawDgSpec {
            kind: MediaKind::Video,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 5,
            frag_idx: 1,
            frag_count: 2,
            pts_us: 0,
            payload: &big_frag,
        });
        assert!(matches!(
            r.push_datagram(k5_1, t0).unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == 5 && f.payload.len() == 2 * 1024 * 1024
        ));
        let w = r.take_stats_window();
        assert_eq!(w.complete_frames, 1);
        assert_eq!(w.lost_frames, 1); // only evicted partial 6

        // Symmetric audio case: oldest audio partial 10 survives when newer audio partial 11 fills budget.
        let mut ra = FrameReassembler::new();
        let huge_audio = vec![0xBBu8; 1024 * 1024];
        for fid in 10..=13u32 {
            let af = raw_dg(RawDgSpec {
                kind: MediaKind::Audio,
                flags: FLAG_KEYFRAME,
                codec_id: 1,
                frame_id: fid,
                frag_idx: 0,
                frag_count: 2,
                pts_us: u64::from(fid) * 20_000,
                payload: &huge_audio,
            });
            assert_eq!(
                ra.push_datagram(af, t0).unwrap(),
                ReassembleOutcome::Incomplete
            );
        }
        let a10_1 = raw_dg(RawDgSpec {
            kind: MediaKind::Audio,
            flags: FLAG_KEYFRAME,
            codec_id: 1,
            frame_id: 10,
            frag_idx: 1,
            frag_count: 2,
            pts_us: 200_000,
            payload: &huge_audio,
        });
        assert!(matches!(
            ra.push_datagram(a10_1, t0).unwrap(),
            ReassembleOutcome::Frame(f) if f.frame_id == 10
        ));
        let wa = ra.take_stats_window();
        assert_eq!(wa.complete_frames, 1);
        assert_eq!(wa.lost_frames, 1); // only evicted newer partial 11
    }
}
