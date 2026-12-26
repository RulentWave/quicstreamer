use std::io;

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::codec::{AudioCodec, VideoCodec};

/// Magic byte starting every reliable-stream media frame header (`'Q'`).
pub const MEDIA_MAGIC: u8 = 0x51;
/// Fixed binary length of [`MediaFrameHeader`].
pub const MEDIA_FRAME_HEADER_LEN: usize = 24;
/// Flag indicating an independently decodable video keyframe (IDR / random access point).
pub const FLAG_KEYFRAME: u8 = 0x01;

/// Hard upper bound for a single encoded video frame payload (4 MiB).
pub const MAX_VIDEO_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Hard upper bound for a single encoded audio frame payload (64 KiB).
pub const MAX_AUDIO_FRAME_BYTES: usize = 64 * 1024;

/// Four-way RFC 1982 modular ordering between two [`SessionEpoch`] values.
/// Encoding the ambiguous half-range case explicitly prevents binary predicates
/// from silently falling through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochOrder {
    Older,
    Equal,
    Newer,
    Ambiguous,
}

/// RFC 1982 modular 16-bit streaming session epoch.
/// Advances monotonically on every `Standby -> Live` start so stale frames from
/// a prior `Live` session on the same persistent ticket are cleanly dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionEpoch(pub u16);

impl SessionEpoch {
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    /// Four-way RFC 1982 modular comparison between `self` and `other`.
    pub const fn cmp_rfc1982(self, other: Self) -> EpochOrder {
        let diff = self.0.wrapping_sub(other.0);
        if diff == 0 {
            EpochOrder::Equal
        } else if diff < 0x8000 {
            EpochOrder::Newer
        } else if diff == 0x8000 {
            EpochOrder::Ambiguous
        } else {
            EpochOrder::Older
        }
    }

    /// Strict RFC 1982 "newer than"; returns `false` on the exact half-range ambiguity.
    pub const fn is_newer_than(self, other: Self) -> bool {
        matches!(self.cmp_rfc1982(other), EpochOrder::Newer)
    }

    /// Strict RFC 1982 "older than".
    pub const fn is_older_than(self, other: Self) -> bool {
        matches!(self.cmp_rfc1982(other), EpochOrder::Older)
    }

    /// True if `self == other` or `other` is strictly newer than `self`.
    pub const fn is_older_or_eq(self, other: Self) -> bool {
        matches!(
            self.cmp_rfc1982(other),
            EpochOrder::Equal | EpochOrder::Older
        )
    }
}

/// Identifies the dedicated reliable QUIC unidirectional stream type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum MediaKind {
    Video = 1,
    Audio = 2,
}

impl MediaKind {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Video),
            2 => Some(Self::Audio),
            _ => None,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn max_frame_bytes(self) -> usize {
        match self {
            Self::Video => MAX_VIDEO_FRAME_BYTES,
            Self::Audio => MAX_AUDIO_FRAME_BYTES,
        }
    }

    pub const fn is_valid_codec_id(self, codec_id: u8) -> bool {
        match self {
            Self::Video => VideoCodec::from_id(codec_id).is_some(),
            Self::Audio => AudioCodec::from_id(codec_id).is_some(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MediaError {
    #[error("invalid media magic byte 0x{0:02x}")]
    BadMagic(u8),
    #[error("invalid media kind {0}")]
    BadKind(u8),
    #[error("invalid codec id {codec_id} for {kind:?}")]
    BadCodecId { kind: MediaKind, codec_id: u8 },
    #[error("reserved media flags set: 0x{0:02x}")]
    ReservedFlags(u8),
    #[error("non-zero reserved header bytes: 0x{0:04x}")]
    ReservedBytes(u16),
    #[error("payload length {len} exceeds maximum {limit} for {kind:?}")]
    PayloadTooLarge {
        kind: MediaKind,
        len: usize,
        limit: usize,
    },
    #[error("payload length mismatch: header declares {expected} bytes, got {actual}")]
    PayloadLengthMismatch { expected: usize, actual: usize },
}

#[derive(Debug, Error)]
pub enum MediaIoError {
    #[error(transparent)]
    Format(#[from] MediaError),
    #[error("media stream I/O error: {0}")]
    Io(#[from] io::Error),
}

/// 24-byte length-prefixed header framing a single encoded media frame on a
/// reliable QUIC unidirectional stream.
///
/// Layout (big-endian):
/// - `[0]`      magic (`0x51`)
/// - `[1]`      `kind` (`1` = Video, `2` = Audio)
/// - `[2]`      `flags` (`0x01` = keyframe; remaining bits must be `0`)
/// - `[3]`      `codec_id`
/// - `[4..6]`   `session_epoch` (`u16`)
/// - `[6..10]`  `frame_id` (`u32`)
/// - `[10..12]` reserved (`0x0000`)
/// - `[12..16]` `payload_len` (`u32`)
/// - `[16..24]` `pts_us` (`u64`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaFrameHeader {
    kind: MediaKind,
    flags: u8,
    codec_id: u8,
    session_epoch: SessionEpoch,
    frame_id: u32,
    payload_len: u32,
    pts_us: u64,
}

impl MediaFrameHeader {
    pub fn try_new(
        kind: MediaKind,
        is_keyframe: bool,
        codec_id: u8,
        session_epoch: SessionEpoch,
        frame_id: u32,
        payload_len: usize,
        pts_us: u64,
    ) -> Result<Self, MediaError> {
        let flags = if is_keyframe { FLAG_KEYFRAME } else { 0 };
        Self::try_from_raw(
            kind,
            flags,
            codec_id,
            session_epoch,
            frame_id,
            0,
            payload_len,
            pts_us,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn try_from_raw(
        kind: MediaKind,
        flags: u8,
        codec_id: u8,
        session_epoch: SessionEpoch,
        frame_id: u32,
        reserved: u16,
        payload_len: usize,
        pts_us: u64,
    ) -> Result<Self, MediaError> {
        if (flags & !FLAG_KEYFRAME) != 0 {
            return Err(MediaError::ReservedFlags(flags));
        }
        if reserved != 0 {
            return Err(MediaError::ReservedBytes(reserved));
        }
        if !kind.is_valid_codec_id(codec_id) {
            return Err(MediaError::BadCodecId { kind, codec_id });
        }
        let limit = kind.max_frame_bytes();
        if payload_len > limit {
            return Err(MediaError::PayloadTooLarge {
                kind,
                len: payload_len,
                limit,
            });
        }
        let len_u32 = u32::try_from(payload_len).map_err(|_| MediaError::PayloadTooLarge {
            kind,
            len: payload_len,
            limit,
        })?;
        Ok(Self {
            kind,
            flags,
            codec_id,
            session_epoch,
            frame_id,
            payload_len: len_u32,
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

    pub const fn video_codec(&self) -> Option<VideoCodec> {
        match self.kind {
            MediaKind::Video => VideoCodec::from_id(self.codec_id),
            MediaKind::Audio => None,
        }
    }

    pub const fn session_epoch(&self) -> SessionEpoch {
        self.session_epoch
    }

    pub const fn frame_id(&self) -> u32 {
        self.frame_id
    }

    pub const fn payload_len_u32(&self) -> u32 {
        self.payload_len
    }

    pub fn payload_len(&self) -> usize {
        // `payload_len` is bounded by `MAX_VIDEO_FRAME_BYTES` (4 MiB) on construction.
        usize::try_from(self.payload_len).unwrap_or(usize::MAX)
    }

    /// Verify that a payload slice matches this header's declared length.
    pub fn validate_payload_len(&self, payload: &[u8]) -> Result<(), MediaError> {
        let expected = self.payload_len();
        if payload.len() != expected {
            return Err(MediaError::PayloadLengthMismatch {
                expected,
                actual: payload.len(),
            });
        }
        Ok(())
    }

    pub const fn pts_us(&self) -> u64 {
        self.pts_us
    }

    pub const fn is_keyframe(&self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }

    pub fn encode(&self, dst: &mut [u8; MEDIA_FRAME_HEADER_LEN]) {
        dst[0] = MEDIA_MAGIC;
        dst[1] = self.kind.as_u8();
        dst[2] = self.flags;
        dst[3] = self.codec_id;
        let epoch = self.session_epoch.0.to_be_bytes();
        dst[4] = epoch[0];
        dst[5] = epoch[1];
        let fid = self.frame_id.to_be_bytes();
        dst[6] = fid[0];
        dst[7] = fid[1];
        dst[8] = fid[2];
        dst[9] = fid[3];
        dst[10] = 0;
        dst[11] = 0;
        let len = self.payload_len.to_be_bytes();
        dst[12] = len[0];
        dst[13] = len[1];
        dst[14] = len[2];
        dst[15] = len[3];
        let pts = self.pts_us.to_be_bytes();
        dst[16] = pts[0];
        dst[17] = pts[1];
        dst[18] = pts[2];
        dst[19] = pts[3];
        dst[20] = pts[4];
        dst[21] = pts[5];
        dst[22] = pts[6];
        dst[23] = pts[7];
    }

    pub fn decode(src: &[u8; MEDIA_FRAME_HEADER_LEN]) -> Result<Self, MediaError> {
        if src[0] != MEDIA_MAGIC {
            return Err(MediaError::BadMagic(src[0]));
        }
        let kind = MediaKind::from_u8(src[1]).ok_or(MediaError::BadKind(src[1]))?;
        let flags = src[2];
        let codec_id = src[3];
        let session_epoch = SessionEpoch(u16::from_be_bytes([src[4], src[5]]));
        let frame_id = u32::from_be_bytes([src[6], src[7], src[8], src[9]]);
        let reserved = u16::from_be_bytes([src[10], src[11]]);
        let payload_len = u32::from_be_bytes([src[12], src[13], src[14], src[15]]);
        let pts_us = u64::from_be_bytes([
            src[16], src[17], src[18], src[19], src[20], src[21], src[22], src[23],
        ]);
        let payload_len_usize =
            usize::try_from(payload_len).map_err(|_| MediaError::PayloadTooLarge {
                kind,
                len: usize::MAX,
                limit: kind.max_frame_bytes(),
            })?;
        Self::try_from_raw(
            kind,
            flags,
            codec_id,
            session_epoch,
            frame_id,
            reserved,
            payload_len_usize,
            pts_us,
        )
    }

    /// Encode header + payload into a single immutable [`Bytes`] buffer suitable
    /// for zero-copy cloning across connected viewers.
    pub fn encode_frame(&self, payload: &[u8]) -> Result<Bytes, MediaError> {
        self.validate_payload_len(payload)?;
        let mut hdr = [0u8; MEDIA_FRAME_HEADER_LEN];
        self.encode(&mut hdr);
        let total = MEDIA_FRAME_HEADER_LEN.saturating_add(payload.len());
        let mut buf = BytesMut::with_capacity(total);
        buf.put_slice(&hdr);
        buf.put_slice(payload);
        Ok(buf.freeze())
    }
}

/// Decoded reliable-stream media frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFrame {
    pub header: MediaFrameHeader,
    pub payload: Bytes,
}

/// Write a validated media frame (`header || payload`) to a reliable stream.
pub async fn write_media_frame<W>(
    writer: &mut W,
    header: &MediaFrameHeader,
    payload: &[u8],
) -> Result<(), MediaIoError>
where
    W: AsyncWrite + Unpin,
{
    header
        .validate_payload_len(payload)
        .map_err(MediaIoError::Format)?;
    let mut hdr = [0u8; MEDIA_FRAME_HEADER_LEN];
    header.encode(&mut hdr);
    writer.write_all(&hdr).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    Ok(())
}

/// Read a single media frame from a reliable stream. Header invariants and the
/// per-kind maximum payload size are verified *before* allocating the payload buffer.
pub async fn read_media_frame<R>(reader: &mut R) -> Result<MediaFrame, MediaIoError>
where
    R: AsyncRead + Unpin,
{
    let mut hdr_bytes = [0u8; MEDIA_FRAME_HEADER_LEN];
    reader.read_exact(&mut hdr_bytes).await?;
    let header = MediaFrameHeader::decode(&hdr_bytes)?;
    let len = header.payload_len();
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok(MediaFrame {
        header,
        payload: Bytes::from(payload),
    })
}

/// Per-window telemetry counters accumulated on the receiver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaStatsWindow {
    pub received_bytes: u64,
    pub received_frames: u32,
    pub dropped_frames: u32,
    pub last_pts_us: u64,
}

/// Reason a video frame was dropped by [`VideoSessionGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    WrongMediaKind,
    StaleEpoch,
    CodecMismatch,
    AwaitingKeyframe,
}

/// Outcome of submitting a decoded frame header to [`VideoSessionGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Accept,
    Drop(DropReason),
}

/// Outcome of applying a control-plane epoch update to [`VideoSessionGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochUpdate {
    Applied,
    Unchanged,
    IgnoredStale,
}

/// Length of the unidirectional media stream preface: `[kind, epoch_be_hi, epoch_be_lo]`.
pub const UNI_STREAM_PREFACE_LEN: usize = 3;

/// Encode the unidirectional media stream preface identifying stream kind and session epoch.
pub const fn encode_uni_stream_preface(
    kind: MediaKind,
    epoch: SessionEpoch,
) -> [u8; UNI_STREAM_PREFACE_LEN] {
    let [hi, lo] = epoch.0.to_be_bytes();
    [kind.as_u8(), hi, lo]
}

/// Decode and validate a unidirectional media stream preface.
pub fn decode_uni_stream_preface(
    raw: &[u8; UNI_STREAM_PREFACE_LEN],
) -> Result<(MediaKind, SessionEpoch), MediaError> {
    let kind = MediaKind::from_u8(raw[0]).ok_or(MediaError::BadKind(raw[0]))?;
    let epoch = SessionEpoch(u16::from_be_bytes([raw[1], raw[2]]));
    Ok((kind, epoch))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodecAuthority {
    /// Learned speculatively from a media frame arriving before control confirmation.
    Provisional,
    /// Confirmed by the control plane (`StreamStarted` / `VideoConfigReady`).
    Confirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LiveGateState {
    codec: VideoCodec,
    epoch: SessionEpoch,
    authority: CodecAuthority,
    awaiting_keyframe: bool,
    last_frame_id: Option<u32>,
}

/// Explicit state of [`VideoSessionGate`], making invalid combinations of
/// epoch expectation, keyframe gating, and standby state unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateState {
    Standby { last_epoch: Option<SessionEpoch> },
    Live(LiveGateState),
}

const fn can_enter_live_from_standby(
    last_epoch: Option<SessionEpoch>,
    incoming: SessionEpoch,
) -> bool {
    match last_epoch {
        None => true,
        Some(prev) => matches!(incoming.cmp_rfc1982(prev), EpochOrder::Newer),
    }
}

/// Lightweight deterministic gate for video and audio frames arriving over
/// reliable QUIC unidirectional streams across persistent-ticket `Standby <-> Live`
/// transitions.
#[derive(Debug)]
pub struct VideoSessionGate {
    state: GateState,
    stats: MediaStatsWindow,
}

impl Default for VideoSessionGate {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoSessionGate {
    pub const fn new() -> Self {
        Self {
            state: GateState::Standby { last_epoch: None },
            stats: MediaStatsWindow {
                received_bytes: 0,
                received_frames: 0,
                dropped_frames: 0,
                last_pts_us: 0,
            },
        }
    }

    /// Set the expected `(codec, session_epoch)` from the control plane.
    /// Rejects older, ambiguous, and (when in `Standby`) already-ended epochs so
    /// late control messages never roll back or resurrect an ended session.
    /// When the same epoch matches a provisional frame-inferred codec, authority
    /// is promoted to `Confirmed` while returning [`EpochUpdate::Unchanged`].
    /// Conflicting codecs on an already `Confirmed` epoch fail closed with
    /// [`EpochUpdate::IgnoredStale`].
    pub fn set_expected(&mut self, codec: VideoCodec, epoch: SessionEpoch) -> EpochUpdate {
        match self.state {
            GateState::Standby { last_epoch } => {
                if !can_enter_live_from_standby(last_epoch, epoch) {
                    return EpochUpdate::IgnoredStale;
                }
            }
            GateState::Live(ref mut live) => match epoch.cmp_rfc1982(live.epoch) {
                EpochOrder::Older | EpochOrder::Ambiguous => return EpochUpdate::IgnoredStale,
                EpochOrder::Equal => {
                    if live.codec == codec {
                        live.authority = CodecAuthority::Confirmed;
                        return EpochUpdate::Unchanged;
                    }
                    if live.authority == CodecAuthority::Confirmed {
                        return EpochUpdate::IgnoredStale;
                    }
                }
                EpochOrder::Newer => {}
            },
        }
        self.state = GateState::Live(LiveGateState {
            codec,
            epoch,
            authority: CodecAuthority::Confirmed,
            awaiting_keyframe: true,
            last_frame_id: None,
        });
        EpochUpdate::Applied
    }

    /// Transition into `Standby` while preserving the last seen epoch so delayed
    /// frames from the ended session remain rejected.
    pub fn enter_standby(&mut self) {
        let last_epoch = match self.state {
            GateState::Standby { last_epoch } => last_epoch,
            GateState::Live(live) => Some(live.epoch),
        };
        self.state = GateState::Standby { last_epoch };
    }

    /// Require a fresh keyframe before accepting further video frames (for
    /// example, after a decoder reset).
    pub const fn mark_awaiting_keyframe(&mut self) {
        if let GateState::Live(ref mut live) = self.state {
            live.awaiting_keyframe = true;
        }
    }

    pub const fn expected_epoch(&self) -> Option<SessionEpoch> {
        match self.state {
            GateState::Standby { .. } => None,
            GateState::Live(live) => Some(live.epoch),
        }
    }

    pub const fn expected_codec(&self) -> Option<VideoCodec> {
        match self.state {
            GateState::Standby { .. } => None,
            GateState::Live(live) => Some(live.codec),
        }
    }

    pub const fn expected_codec_id(&self) -> Option<u8> {
        match self.state {
            GateState::Standby { .. } => None,
            GateState::Live(live) => Some(live.codec.id()),
        }
    }

    pub const fn is_awaiting_keyframe(&self) -> bool {
        match self.state {
            GateState::Standby { .. } => true,
            GateState::Live(live) => live.awaiting_keyframe,
        }
    }

    pub const fn last_good_frame_id(&self) -> Option<u32> {
        match self.state {
            GateState::Standby { .. } => None,
            GateState::Live(live) => live.last_frame_id,
        }
    }

    pub fn take_stats_window(&mut self) -> MediaStatsWindow {
        std::mem::take(&mut self.stats)
    }

    fn record_wire_bytes(&mut self, header: &MediaFrameHeader) {
        let wire_bytes = u64::try_from(MEDIA_FRAME_HEADER_LEN)
            .unwrap_or(0)
            .saturating_add(u64::from(header.payload_len));
        self.stats.received_bytes = self.stats.received_bytes.saturating_add(wire_bytes);
    }

    fn apply_video_frame_to_live(
        live: &mut LiveGateState,
        stats: &mut MediaStatsWindow,
        is_key: bool,
        frame_id: u32,
        pts_us: u64,
    ) -> GateDecision {
        if live.awaiting_keyframe {
            if !is_key {
                stats.dropped_frames = stats.dropped_frames.saturating_add(1);
                return GateDecision::Drop(DropReason::AwaitingKeyframe);
            }
            live.awaiting_keyframe = false;
        }
        live.last_frame_id = Some(frame_id);
        stats.received_frames = stats.received_frames.saturating_add(1);
        stats.last_pts_us = pts_us;
        GateDecision::Accept
    }

    /// Validate an incoming audio frame header against the active session epoch.
    /// Fails closed on `Standby` and any epoch not strictly equal to the active `Live` epoch.
    pub fn accept_audio_frame(&mut self, header: &MediaFrameHeader) -> GateDecision {
        if header.kind() != MediaKind::Audio {
            return GateDecision::Drop(DropReason::WrongMediaKind);
        }
        self.record_wire_bytes(header);
        let live_epoch = match self.state {
            GateState::Standby { .. } => return GateDecision::Drop(DropReason::StaleEpoch),
            GateState::Live(live) => live.epoch,
        };
        match header.session_epoch().cmp_rfc1982(live_epoch) {
            EpochOrder::Equal => GateDecision::Accept,
            EpochOrder::Older | EpochOrder::Newer | EpochOrder::Ambiguous => {
                GateDecision::Drop(DropReason::StaleEpoch)
            }
        }
    }

    pub fn accept_frame(&mut self, header: &MediaFrameHeader) -> GateDecision {
        let Some(codec) = header.video_codec() else {
            return GateDecision::Drop(DropReason::WrongMediaKind);
        };
        self.record_wire_bytes(header);

        let epoch = header.session_epoch();
        let is_key = header.is_keyframe();
        let frame_id = header.frame_id();
        let pts_us = header.pts_us();
        match self.state {
            GateState::Live(ref mut live) => match epoch.cmp_rfc1982(live.epoch) {
                EpochOrder::Older | EpochOrder::Ambiguous => {
                    GateDecision::Drop(DropReason::StaleEpoch)
                }
                EpochOrder::Equal => {
                    if codec != live.codec {
                        return GateDecision::Drop(DropReason::CodecMismatch);
                    }
                    Self::apply_video_frame_to_live(live, &mut self.stats, is_key, frame_id, pts_us)
                }
                EpochOrder::Newer => {
                    *live = LiveGateState {
                        codec,
                        epoch,
                        authority: CodecAuthority::Provisional,
                        awaiting_keyframe: true,
                        last_frame_id: None,
                    };
                    Self::apply_video_frame_to_live(live, &mut self.stats, is_key, frame_id, pts_us)
                }
            },
            GateState::Standby { last_epoch } => {
                if !can_enter_live_from_standby(last_epoch, epoch) {
                    return GateDecision::Drop(DropReason::StaleEpoch);
                }
                let mut live = LiveGateState {
                    codec,
                    epoch,
                    authority: CodecAuthority::Provisional,
                    awaiting_keyframe: true,
                    last_frame_id: None,
                };
                let decision = Self::apply_video_frame_to_live(
                    &mut live,
                    &mut self.stats,
                    is_key,
                    frame_id,
                    pts_us,
                );
                self.state = GateState::Live(live);
                decision
            }
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn session_epoch_rfc1982_antisymmetry() {
        let a = SessionEpoch(kani::any());
        let b = SessionEpoch(kani::any());
        assert!(!(a.is_newer_than(b) && b.is_newer_than(a)));
        assert!(!a.is_newer_than(a));
        assert_eq!(a.is_older_than(b), b.is_newer_than(a));
        let half = SessionEpoch(a.0.wrapping_add(0x8000));
        assert_eq!(a.cmp_rfc1982(half), EpochOrder::Ambiguous);
        assert_eq!(half.cmp_rfc1982(a), EpochOrder::Ambiguous);
        assert!(!a.is_newer_than(half));
        assert!(!half.is_newer_than(a));
    }

    #[kani::proof]
    fn video_session_gate_rejects_older_ambiguous_and_mismatched_codec() {
        let exp_epoch = SessionEpoch(kani::any());
        let incoming_epoch = SessionEpoch(kani::any());
        let is_key: bool = kani::any();
        let mut gate = VideoSessionGate::new();
        assert_eq!(
            gate.set_expected(VideoCodec::H264, exp_epoch),
            EpochUpdate::Applied
        );
        // Open the gate with a valid keyframe so `!awaiting_keyframe` is also tested.
        let open_hdr = MediaFrameHeader::try_new(
            MediaKind::Video,
            true,
            VideoCodec::H264.id(),
            exp_epoch,
            1,
            4,
            10,
        )
        .unwrap();
        assert_eq!(gate.accept_frame(&open_hdr), GateDecision::Accept);

        let mismatch_hdr = MediaFrameHeader::try_new(
            MediaKind::Video,
            is_key,
            VideoCodec::Vp9.id(),
            incoming_epoch,
            2,
            4,
            20,
        )
        .unwrap();
        let decision = gate.accept_frame(&mismatch_hdr);
        match incoming_epoch.cmp_rfc1982(exp_epoch) {
            EpochOrder::Older | EpochOrder::Ambiguous => {
                assert_eq!(decision, GateDecision::Drop(DropReason::StaleEpoch));
            }
            EpochOrder::Equal => {
                assert_eq!(decision, GateDecision::Drop(DropReason::CodecMismatch));
            }
            EpochOrder::Newer => {
                let expected = if is_key {
                    GateDecision::Accept
                } else {
                    GateDecision::Drop(DropReason::AwaitingKeyframe)
                };
                assert_eq!(decision, expected);
            }
        }
    }

    #[kani::proof]
    fn accept_audio_frame_gates_strictly_on_live_equal_epoch() {
        let exp_epoch = SessionEpoch(kani::any());
        let incoming_epoch = SessionEpoch(kani::any());
        let mut gate = VideoSessionGate::new();
        let hdr = MediaFrameHeader::try_new(
            MediaKind::Audio,
            false,
            AudioCodec::Opus.id(),
            incoming_epoch,
            1,
            4,
            10,
        )
        .unwrap();
        assert_eq!(
            gate.accept_audio_frame(&hdr),
            GateDecision::Drop(DropReason::StaleEpoch)
        );
        assert_eq!(
            gate.set_expected(VideoCodec::H264, exp_epoch),
            EpochUpdate::Applied
        );
        let expected = match incoming_epoch.cmp_rfc1982(exp_epoch) {
            EpochOrder::Equal => GateDecision::Accept,
            EpochOrder::Older | EpochOrder::Newer | EpochOrder::Ambiguous => {
                GateDecision::Drop(DropReason::StaleEpoch)
            }
        };
        assert_eq!(gate.accept_audio_frame(&hdr), expected);
    }

    #[kani::proof]
    fn standby_rejects_same_older_and_ambiguous_epochs() {
        let prev = SessionEpoch(kani::any());
        let incoming = SessionEpoch(kani::any());
        let mut gate = VideoSessionGate::new();
        assert_eq!(
            gate.set_expected(VideoCodec::H264, prev),
            EpochUpdate::Applied
        );
        gate.enter_standby();
        let upd = gate.set_expected(VideoCodec::Vp9, incoming);
        match incoming.cmp_rfc1982(prev) {
            EpochOrder::Newer => assert_eq!(upd, EpochUpdate::Applied),
            EpochOrder::Equal | EpochOrder::Older | EpochOrder::Ambiguous => {
                assert_eq!(upd, EpochUpdate::IgnoredStale);
                let hdr = MediaFrameHeader::try_new(
                    MediaKind::Video,
                    true,
                    VideoCodec::Vp9.id(),
                    incoming,
                    1,
                    4,
                    10,
                )
                .unwrap();
                assert_eq!(
                    gate.accept_frame(&hdr),
                    GateDecision::Drop(DropReason::StaleEpoch)
                );
            }
        }
    }

    #[kani::proof]
    fn set_expected_rejects_older_and_ambiguous_epochs() {
        let cur = SessionEpoch(kani::any());
        let incoming = SessionEpoch(kani::any());
        let mut gate = VideoSessionGate::new();
        assert_eq!(
            gate.set_expected(VideoCodec::H264, cur),
            EpochUpdate::Applied
        );
        let upd = gate.set_expected(VideoCodec::Vp9, incoming);
        match incoming.cmp_rfc1982(cur) {
            EpochOrder::Newer => {
                assert_eq!(upd, EpochUpdate::Applied);
                assert_eq!(gate.expected_epoch(), Some(incoming));
                assert_eq!(gate.expected_codec(), Some(VideoCodec::Vp9));
            }
            EpochOrder::Equal | EpochOrder::Older | EpochOrder::Ambiguous => {
                assert_eq!(upd, EpochUpdate::IgnoredStale);
                assert_eq!(gate.expected_epoch(), Some(cur));
                assert_eq!(gate.expected_codec(), Some(VideoCodec::H264));
            }
        }
    }

    #[kani::proof]
    fn header_decode_roundtrip_and_bounds() {
        let raw: [u8; MEDIA_FRAME_HEADER_LEN] = kani::any();
        if let Ok(hdr) = MediaFrameHeader::decode(&raw) {
            assert!(hdr.payload_len() <= hdr.kind().max_frame_bytes());
            assert_eq!(hdr.flags() & !FLAG_KEYFRAME, 0);
            assert!(hdr.kind().is_valid_codec_id(hdr.codec_id()));
            let mut reencoded = [0u8; MEDIA_FRAME_HEADER_LEN];
            hdr.encode(&mut reencoded);
            assert_eq!(reencoded, raw);
        }
    }
}

#[cfg(test)]
mod tests;
