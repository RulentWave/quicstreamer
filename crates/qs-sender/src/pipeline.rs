use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use gstreamer_video::UpstreamForceKeyUnitEvent;
use qs_proto::{
    SessionEpoch, VideoCodec, av1_codec_string_from_obu, ensure_av1_sequence_header,
    extract_av1_sequence_header, h264_codec_string_from_annexb, h265_codec_string_from_annexb,
};
use thiserror::Error;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::audio_pw::{AudioSelection, AudioTargetSpec};
use crate::config::{
    MAX_AUDIO_BITRATE_BPS, MAX_AV1_HEIGHT, MAX_AV1_WIDTH, MAX_H264_DIM, MAX_VIDEO_BITRATE_KBPS,
    MIN_AUDIO_BITRATE_BPS, MIN_VIDEO_BITRATE_KBPS, OpusFrameMs, RateControlMode,
};
use crate::encoder::{
    BitrateSpec, BitrateUnit, DiscoveredEncoder, EncoderBackendKind, EncoderRegistry, QpProps,
    RateControlStrategy, SpeedPresetKind, SpeedPresetSpec,
};

const PIPELINE_STOP_TIMEOUT: Duration = Duration::from_secs(3);
/// Relaxed bounded queue between capture and encoder for reliable-stream delivery.
pub const VIDEO_PRE_ENC_QUEUE_BUFFERS: u32 = 4;
/// Relaxed bounded buffer pool on video appsink.
pub const VIDEO_APPSINK_MAX_BUFFERS: u32 = 4;
/// Bounded buffer pool on audio appsink.
pub const AUDIO_APPSINK_MAX_BUFFERS: u32 = 8;

/// Typed errors returned by linear video and audio pipeline construction/startup.
#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("GStreamer initialization failed: {0}")]
    Init(String),
    #[error("no GStreamer video encoder found for {0:?}")]
    NoEncoder(VideoCodec),
    #[error("failed to create GStreamer element '{element}': {reason}")]
    Element {
        element: &'static str,
        reason: String,
    },
    #[error("failed to link {kind} pipeline: {reason}")]
    Link { kind: &'static str, reason: String },
    #[error("failed to transition {kind} pipeline to PLAYING: {reason}")]
    StateChange { kind: &'static str, reason: String },
    #[error("invalid pipeline configuration: {0}")]
    InvalidConfig(&'static str),
}

/// Identifies the source of a bus event emitted by a running pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineSource {
    Video { session_epoch: SessionEpoch },
    Audio { session_epoch: SessionEpoch },
}

/// Bus event emitted asynchronously by a video or audio pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineEvent {
    Error {
        source: PipelineSource,
        message: String,
    },
    Eos {
        source: PipelineSource,
    },
}

/// Unified raw frame capture source shared by production Portal/PipeWire,
/// `--synthetic` mode, and integration tests.
pub enum VideoCaptureSource {
    PipeWire {
        fd: OwnedFd,
        node_id: u32,
        keepalive_ms: i32,
        src_width: Option<u32>,
        src_height: Option<u32>,
    },
    Synthetic {
        width: u32,
        height: u32,
        source_fps: u32,
    },
    CustomElement {
        element: gst::Element,
        src_width: Option<u32>,
        src_height: Option<u32>,
    },
}

impl VideoCaptureSource {
    pub const fn dims(&self) -> (Option<u32>, Option<u32>) {
        match self {
            Self::PipeWire {
                src_width,
                src_height,
                ..
            }
            | Self::CustomElement {
                src_width,
                src_height,
                ..
            } => (*src_width, *src_height),
            Self::Synthetic { width, height, .. } => (Some(*width), Some(*height)),
        }
    }

    pub const fn is_synthetic(&self) -> bool {
        matches!(self, Self::Synthetic { .. })
    }

    fn into_element_and_fd(self) -> Result<(gst::Element, Option<OwnedFd>), PipelineError> {
        gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
        match self {
            Self::PipeWire {
                fd,
                node_id,
                keepalive_ms,
                ..
            } => Ok((make_pipewire_video_src(node_id, keepalive_ms)?, Some(fd))),
            Self::Synthetic {
                width,
                height,
                source_fps,
            } => Ok((
                build_synthetic_capture_bin(width, height, source_fps)?,
                None,
            )),
            Self::CustomElement { element, .. } => Ok((element, None)),
        }
    }
}

/// Strictly monotonic PTS tracker ensuring timestamps never jump backward.
#[derive(Debug, Default)]
pub struct MonotonicPtsTracker {
    last_emitted_pts_us: Mutex<Option<u64>>,
}

impl MonotonicPtsTracker {
    pub const fn new() -> Self {
        Self {
            last_emitted_pts_us: Mutex::new(None),
        }
    }

    pub fn map_pts(&self, raw_pts_us: u64) -> u64 {
        let mut guard = self
            .last_emitted_pts_us
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let emitted = match *guard {
            Some(last) if raw_pts_us <= last => last.saturating_add(1),
            Some(_) | None => raw_pts_us,
        };
        *guard = Some(emitted);
        emitted
    }

    pub fn last_emitted_pts_us(&self) -> Option<u64> {
        *self
            .last_emitted_pts_us
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Encoded video frame emitted by [`VideoPipeline`].
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub codec: VideoCodec,
    pub session_epoch: SessionEpoch,
    pub is_keyframe: bool,
    pub pts_us: u64,
    pub width: u32,
    pub height: u32,
    pub codec_string: String,
    pub data: Bytes,
}

/// Encoded audio frame emitted by [`AudioPipeline`].
#[derive(Debug, Clone)]
pub struct EncodedAudioFrame {
    pub session_epoch: SessionEpoch,
    pub pts_us: u64,
    pub data: Bytes,
}

/// Immutable stream parameters chosen before starting a [`VideoPipeline`].
#[derive(Debug, Clone)]
pub struct VideoParams {
    pub codec: VideoCodec,
    pub session_epoch: SessionEpoch,
    pub src_width: Option<u32>,
    pub src_height: Option<u32>,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub encoder_factory: Option<String>,
    pub rate_control: RateControlMode,
    pub qp: Option<u32>,
    pub speed_preset: Option<u32>,
}

/// Safe `key-int-max` clamped to GStreamer VA encoder range (`30..=1024`).
pub const fn compute_key_int_max(fps: u32) -> u32 {
    let raw = fps.saturating_mul(5);
    if raw < 30 {
        30
    } else if raw > 1024 {
        1024
    } else {
        raw
    }
}

/// Encoder hardware minimum resolution limits (for example, `vah265enc` requires width >= 130).
pub const fn encoder_min_dims(codec: VideoCodec) -> (u32, u32) {
    match codec {
        VideoCodec::H265 => (130, 128),
        VideoCodec::Av1 | VideoCodec::H264 | VideoCodec::Vp9 => (128, 128),
    }
}

/// Encoder hardware maximum resolution limits.
pub const fn encoder_max_dims(codec: VideoCodec) -> (u32, u32) {
    match codec {
        VideoCodec::Av1 | VideoCodec::H265 => (MAX_AV1_WIDTH, MAX_AV1_HEIGHT),
        VideoCodec::H264 | VideoCodec::Vp9 => (MAX_H264_DIM, MAX_H264_DIM),
    }
}

/// Clamp even dimensions into `[min_w..=max_w]` x `[min_h..=max_h]`.
pub fn clamp_even_dims(w: u32, h: u32, min_dims: (u32, u32), max_dims: (u32, u32)) -> (u32, u32) {
    let min_w = min_dims.0.saturating_add(1) & !1;
    let min_h = min_dims.1.saturating_add(1) & !1;
    let max_w = (max_dims.0 & !1).max(min_w);
    let max_h = (max_dims.1 & !1).max(min_h);
    let ow = w.clamp(min_w, max_w) & !1;
    let oh = h.clamp(min_h, max_h) & !1;
    (ow.max(min_w), oh.max(min_h))
}

/// Compute even output dimensions fitting within `(max_w, max_h)` while preserving aspect ratio.
pub fn fit_even_dimensions(
    src_w: Option<u32>,
    src_h: Option<u32>,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32)> {
    let (sw, sh) = match (src_w, src_h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (u64::from(w), u64::from(h)),
        (Some(_) | None, _) => return None,
    };
    let mw = u64::from(max_w.max(128));
    let mh = u64::from(max_h.max(128));
    let (ow_u64, oh_u64) = if sw <= mw && sh <= mh {
        (sw, sh)
    } else if mw.saturating_mul(sh) <= mh.saturating_mul(sw) {
        // Width is the limiting factor.
        let scaled_h = sh.saturating_mul(mw).saturating_add(sw / 2) / sw;
        (mw, scaled_h)
    } else {
        // Height is the limiting factor.
        let scaled_w = sw.saturating_mul(mh).saturating_add(sh / 2) / sh;
        (scaled_w, mh)
    };
    let ow = u32::try_from(ow_u64)
        .unwrap_or(max_w)
        .clamp(128, max_w.max(128))
        & !1;
    let oh = u32::try_from(oh_u64)
        .unwrap_or(max_h)
        .clamp(128, max_h.max(128))
        & !1;
    Some((ow, oh))
}

fn u32_to_i32_clamped(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

fn apply_dim_field(
    s: gst::structure::Builder,
    name: &str,
    fixed: Option<u32>,
    min_val: u32,
    max_val: u32,
) -> gst::structure::Builder {
    let lo_u = min_val.max(128);
    let hi_u = max_val.max(lo_u);
    let lo = u32_to_i32_clamped(lo_u);
    let hi = u32_to_i32_clamped(hi_u);
    if let Some(v) = fixed {
        s.field(name, u32_to_i32_clamped(v.clamp(lo_u, hi_u)))
    } else if hi <= lo {
        s.field(name, lo)
    } else {
        s.field(name, gst::IntRange::new(lo, hi))
    }
}

/// Whether a VA-API post-processing element is present for zero-copy capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaPostproc {
    Present,
    Absent,
}

/// Whether raw video frames come from live PipeWire capture or synthetic test input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSourceKind {
    Live,
    Synthetic,
}

/// Build raw video caps allowing zero-copy `memory:VAMemory` negotiation with a
/// fallback system-memory structure.
pub fn build_raw_video_caps_for_format(
    target_dims: Option<(u32, u32)>,
    min_dims: (u32, u32),
    max_dims: (u32, u32),
    fps: u32,
    format: &str,
    va_postproc: VaPostproc,
    source_kind: CaptureSourceKind,
) -> Result<gst::Caps, PipelineError> {
    let make_struct = |with_va: bool| {
        let mut s = gst::Structure::builder("video/x-raw").field("format", format);
        s = apply_dim_field(s, "width", target_dims.map(|d| d.0), min_dims.0, max_dims.0);
        s = apply_dim_field(
            s,
            "height",
            target_dims.map(|d| d.1),
            min_dims.1,
            max_dims.1,
        );
        if source_kind == CaptureSourceKind::Synthetic {
            s = s.field(
                "framerate",
                gst::Fraction::new(u32_to_i32_clamped(fps.max(1)), 1),
            );
        }
        let built = s.build();
        if with_va {
            (built, gst::CapsFeatures::new(["memory:VAMemory"]))
        } else {
            (built, gst::CapsFeatures::new_empty())
        }
    };

    let mut caps = gst::Caps::new_empty();
    let caps_mut = caps.get_mut().ok_or(PipelineError::InvalidConfig(
        "newly created caps not writable",
    ))?;
    if va_postproc == VaPostproc::Present && source_kind == CaptureSourceKind::Live {
        let (s_va, f_va) = make_struct(true);
        caps_mut.append_structure_full(s_va, Some(f_va));
    }
    let (s_sys, f_sys) = make_struct(false);
    caps_mut.append_structure_full(s_sys, Some(f_sys));
    Ok(caps)
}

/// Non-blocking coded-frame forwarder that repairs inter-frame reference chains
/// after overflow by gating delta frames and signaling the event loop to drain
/// stale queued frames before calling `force_keyframe()`.
pub struct VideoFrameForwarder {
    tx: mpsc::Sender<EncodedVideoFrame>,
    needs_keyframe: AtomicBool,
    downstream_closed: AtomicBool,
    pli_notify: Arc<Notify>,
}

impl VideoFrameForwarder {
    pub fn new(tx: mpsc::Sender<EncodedVideoFrame>, pli_notify: Arc<Notify>) -> Self {
        Self {
            tx,
            needs_keyframe: AtomicBool::new(false),
            downstream_closed: AtomicBool::new(false),
            pli_notify,
        }
    }

    pub fn request_keyframe(&self) {
        self.needs_keyframe.store(true, Ordering::Release);
        self.pli_notify.notify_one();
    }

    pub fn needs_keyframe(&self) -> bool {
        self.needs_keyframe.load(Ordering::Acquire)
    }

    /// Returns `false` once downstream has closed so the appsink stops gracefully.
    pub fn forward(&self, frame: EncodedVideoFrame) -> bool {
        if self.downstream_closed.load(Ordering::Acquire) {
            return false;
        }
        if self.needs_keyframe.load(Ordering::Acquire) && !frame.is_keyframe {
            return true;
        }
        let is_key = frame.is_keyframe;
        match self.tx.try_send(frame) {
            Ok(()) => {
                if is_key {
                    self.needs_keyframe.store(false, Ordering::Release);
                }
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.needs_keyframe.store(true, Ordering::Release);
                self.pli_notify.notify_one();
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.downstream_closed.store(true, Ordering::Release);
                false
            }
        }
    }
}

pub fn make_pipewire_video_src(
    node_id: u32,
    keepalive_ms: i32,
) -> Result<gst::Element, PipelineError> {
    gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
    gst::ElementFactory::make("pipewiresrc")
        .property("path", node_id.to_string())
        .property("do-timestamp", true)
        .property("keepalive-time", keepalive_ms)
        .build()
        .map_err(|e| PipelineError::Element {
            element: "pipewiresrc",
            reason: e.to_string(),
        })
}

/// Build a synthetic capture bin emitting `BGRx` frames tagged with PipeWire-like
/// variable framerate (`0/1` via `capssetter` when installed).
pub fn build_synthetic_capture_bin(
    width: u32,
    height: u32,
    source_fps: u32,
) -> Result<gst::Element, PipelineError> {
    gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
    let w = width.max(128) & !1;
    let h = height.max(128) & !1;
    let fps = source_fps.max(1);
    let bin = gst::Bin::new();
    let vts = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .property_from_str("pattern", "ball")
        .build()
        .map_err(|e| PipelineError::Element {
            element: "videotestsrc",
            reason: e.to_string(),
        })?;
    let fixed_caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRx")
        .field("width", u32_to_i32_clamped(w))
        .field("height", u32_to_i32_clamped(h))
        .field("framerate", gst::Fraction::new(u32_to_i32_clamped(fps), 1))
        .build();
    let cf = gst::ElementFactory::make("capsfilter")
        .property("caps", fixed_caps)
        .build()
        .map_err(|e| PipelineError::Element {
            element: "capsfilter",
            reason: e.to_string(),
        })?;
    let src_pad = if gst::ElementFactory::find("capssetter").is_some() {
        let vfr_caps = gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(0, 1))
            .build();
        let cs = gst::ElementFactory::make("capssetter")
            .property("replace", false)
            .property("caps", vfr_caps)
            .build()
            .map_err(|e| PipelineError::Element {
                element: "capssetter",
                reason: e.to_string(),
            })?;
        bin.add_many([&vts, &cf, &cs])
            .map_err(|e| PipelineError::Link {
                kind: "synthetic",
                reason: e.to_string(),
            })?;
        gst::Element::link_many([&vts, &cf, &cs]).map_err(|e| PipelineError::Link {
            kind: "synthetic",
            reason: e.to_string(),
        })?;
        cs.static_pad("src")
            .ok_or(PipelineError::InvalidConfig("capssetter missing src pad"))?
    } else {
        bin.add_many([&vts, &cf]).map_err(|e| PipelineError::Link {
            kind: "synthetic",
            reason: e.to_string(),
        })?;
        gst::Element::link_many([&vts, &cf]).map_err(|e| PipelineError::Link {
            kind: "synthetic",
            reason: e.to_string(),
        })?;
        cf.static_pad("src")
            .ok_or(PipelineError::InvalidConfig("capsfilter missing src pad"))?
    };
    let ghost = gst::GhostPad::with_target(&src_pad).map_err(|e| PipelineError::Link {
        kind: "synthetic",
        reason: e.to_string(),
    })?;
    ghost.set_active(true).map_err(|e| PipelineError::Link {
        kind: "synthetic",
        reason: e.to_string(),
    })?;
    bin.add_pad(&ghost).map_err(|e| PipelineError::Link {
        kind: "synthetic",
        reason: e.to_string(),
    })?;
    Ok(bin.upcast())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SvtAv1RateProps {
    target_bitrate: u32,
    max_bitrate: u32,
    crf: i32,
}

fn compute_svtav1_rate_props(mode: RateControlMode, bitrate_kbps: u32, qp: u32) -> SvtAv1RateProps {
    let br = bitrate_kbps.clamp(100, 100_000);
    let crf_i32 = i32::try_from(qp.clamp(1, 63)).unwrap_or(35);
    match mode {
        RateControlMode::Vbr | RateControlMode::Cbr => SvtAv1RateProps {
            target_bitrate: br,
            max_bitrate: 0,
            crf: -1,
        },
        RateControlMode::Cqp => SvtAv1RateProps {
            target_bitrate: 0,
            max_bitrate: 0,
            crf: crf_i32,
        },
        RateControlMode::Qvbr => SvtAv1RateProps {
            target_bitrate: 0,
            max_bitrate: br,
            crf: crf_i32,
        },
    }
}

fn apply_svtav1_props(encoder: &gst::Element, props: SvtAv1RateProps) {
    set_i32_prop_clamped(encoder, "crf", props.crf);
    set_int_or_uint_prop(encoder, "target-bitrate", u64::from(props.target_bitrate));
    set_int_or_uint_prop(encoder, "max-bitrate", u64::from(props.max_bitrate));
}

fn set_i32_prop_clamped(elem: &gst::Element, prop: &str, value: i32) {
    let Some(pspec) = elem.find_property(prop) else {
        return;
    };
    if let Ok(i) = pspec.clone().downcast::<glib::ParamSpecInt>() {
        elem.set_property(prop, value.clamp(i.minimum(), i.maximum()));
    } else if value >= 0
        && let Ok(u) = pspec.clone().downcast::<glib::ParamSpecUInt>()
        && let Ok(v) = u32::try_from(value)
    {
        elem.set_property(prop, v.clamp(u.minimum(), u.maximum()));
    } else if let Ok(i) = pspec.downcast::<glib::ParamSpecInt64>() {
        elem.set_property(prop, i64::from(value).clamp(i.minimum(), i.maximum()));
    }
}

fn set_enum_or_flags_nick_checked(elem: &gst::Element, prop: &str, nick: &str) {
    let Some(pspec) = elem.find_property(prop) else {
        return;
    };
    let val_type = pspec.value_type();
    let valid_nick = if let Some(enum_class) = glib::EnumClass::with_type(val_type) {
        enum_class.value_by_nick(nick).is_some()
    } else if let Some(flags_class) = glib::FlagsClass::with_type(val_type) {
        flags_class.value_by_nick(nick).is_some()
    } else {
        false
    };
    if valid_nick {
        elem.set_property_from_str(prop, nick);
    }
}

fn set_int_or_uint_prop(elem: &gst::Element, prop: &str, value: u64) {
    let Some(pspec) = elem.find_property(prop) else {
        return;
    };
    if let Ok(u) = pspec.clone().downcast::<glib::ParamSpecUInt>() {
        let clamped = value.clamp(u64::from(u.minimum()), u64::from(u.maximum()));
        if let Ok(v) = u32::try_from(clamped) {
            elem.set_property(prop, v);
        }
    } else if let Ok(i) = pspec.clone().downcast::<glib::ParamSpecInt>() {
        let min = u64::try_from(i.minimum().max(0)).unwrap_or(0);
        let max = u64::try_from(i.maximum().max(0)).unwrap_or(u64::from(u32::MAX));
        if let Ok(v) = i32::try_from(value.clamp(min, max)) {
            elem.set_property(prop, v);
        }
    } else if let Ok(u) = pspec.clone().downcast::<glib::ParamSpecUInt64>() {
        elem.set_property(prop, value.clamp(u.minimum(), u.maximum()));
    } else if let Ok(i) = pspec.clone().downcast::<glib::ParamSpecInt64>() {
        let min = u64::try_from(i.minimum().max(0)).unwrap_or(0);
        let max = u64::try_from(i.maximum().max(0)).unwrap_or(u64::MAX);
        if let Ok(v) = i64::try_from(value.clamp(min, max)) {
            elem.set_property(prop, v);
        }
    }
}

pub(crate) fn compute_bitrate_value(spec: &BitrateSpec, kbps: u32) -> u64 {
    let raw = match spec.unit {
        BitrateUnit::Kbps => u64::from(kbps),
        BitrateUnit::Bps => u64::from(kbps).saturating_mul(1_000),
    };
    let capped = if spec.signed {
        raw.min(u64::try_from(i32::MAX).unwrap_or(u64::MAX))
    } else {
        raw
    };
    capped.clamp(u64::from(spec.min), u64::from(spec.max))
}

pub(crate) fn resolve_speed_enum_nick(spec: &SpeedPresetSpec, val: u32) -> Option<&str> {
    let clamped = i32::try_from(val.clamp(spec.min, spec.max)).ok()?;
    match &spec.kind {
        SpeedPresetKind::Enum(evs) => evs
            .iter()
            .find(|(v, _)| *v == clamped)
            .map(|(_, nick)| nick.as_str()),
        SpeedPresetKind::Numeric => None,
    }
}

fn apply_bitrate_for_spec(encoder: &gst::Element, info: &DiscoveredEncoder, kbps: u32) {
    let Some(ref spec) = info.bitrate_spec else {
        return;
    };
    let clamped = kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
    let raw = compute_bitrate_value(spec, clamped);
    set_int_or_uint_prop(encoder, spec.property, raw);
}

fn apply_encoder_qp(
    encoder: &gst::Element,
    info: &DiscoveredEncoder,
    mode: RateControlMode,
    qp: u32,
) {
    let Some(spec) = info.qp_spec.as_ref() else {
        return;
    };
    let clamped = u64::from(qp.clamp(spec.min, spec.max));
    match spec.props {
        QpProps::Single(prop) => set_int_or_uint_prop(encoder, prop, clamped),
        QpProps::PerFrame { i, p, b } => {
            set_int_or_uint_prop(encoder, i, clamped);
            if mode == RateControlMode::Cqp {
                set_int_or_uint_prop(encoder, p, clamped);
                if let Some(b_prop) = b {
                    set_int_or_uint_prop(encoder, b_prop, clamped);
                }
            }
        }
    }
}

fn apply_rate_state(
    encoder: &gst::Element,
    info: &DiscoveredEncoder,
    mode: RateControlMode,
    bitrate_kbps: u32,
    qp: u32,
) {
    match &info.rc_strategy {
        RateControlStrategy::SvtAv1 => {
            apply_svtav1_props(encoder, compute_svtav1_rate_props(mode, bitrate_kbps, qp));
        }
        RateControlStrategy::EnumProp { .. } | RateControlStrategy::X264Pass { .. } => {
            if let Some((prop, nick)) = info.rc_strategy.enum_nick_for(mode) {
                encoder.set_property_from_str(prop, nick);
            }
            if mode.uses_bitrate() {
                apply_bitrate_for_spec(encoder, info, bitrate_kbps);
            }
            if mode.uses_qp() {
                apply_encoder_qp(encoder, info, mode, qp);
            }
        }
        RateControlStrategy::Fixed => {
            if mode.uses_bitrate() {
                apply_bitrate_for_spec(encoder, info, bitrate_kbps);
            }
        }
    }
}

fn apply_encoder_speed(encoder: &gst::Element, info: &DiscoveredEncoder, val: u32) {
    let Some(spec) = info.speed_spec.as_ref() else {
        return;
    };
    match &spec.kind {
        SpeedPresetKind::Enum(_) => {
            if let Some(nick) = resolve_speed_enum_nick(spec, val) {
                encoder.set_property_from_str(spec.property, nick);
            }
        }
        SpeedPresetKind::Numeric => {
            set_int_or_uint_prop(
                encoder,
                spec.property,
                u64::from(val.clamp(spec.min, spec.max)),
            );
        }
    }
}

// `gst::MessageView` is an external `#[non_exhaustive]` enum with 30+ variants.
#[allow(clippy::wildcard_enum_match_arm)]
fn spawn_bus_watcher(
    pipeline: &gst::Pipeline,
    source: PipelineSource,
    event_tx: mpsc::Sender<PipelineEvent>,
) -> Option<JoinHandle<()>> {
    let bus = pipeline.bus()?;
    Some(tokio::spawn(async move {
        let mut stream = bus.stream();
        while let Some(msg) = stream.next().await {
            match msg.view() {
                gst::MessageView::Error(err) => {
                    let message = format!("{} ({:?})", err.error(), err.debug());
                    warn!("GStreamer bus error on {source:?}: {message}");
                    let _ = event_tx
                        .send(PipelineEvent::Error { source, message })
                        .await;
                    break;
                }
                gst::MessageView::Eos(_) => {
                    info!("GStreamer bus EOS on {source:?}");
                    let _ = event_tx.send(PipelineEvent::Eos { source }).await;
                    break;
                }
                gst::MessageView::Warning(w) => {
                    debug!(
                        "GStreamer warning on {source:?}: {} ({:?})",
                        w.error(),
                        w.debug()
                    );
                }
                // `gst::MessageView` is an external `#[non_exhaustive]` enum with 30+ variants.
                #[allow(clippy::wildcard_enum_match_arm)]
                _ => {}
            }
        }
    }))
}

async fn stop_gst_pipeline(pipeline: gst::Pipeline, bus_task: Option<JoinHandle<()>>, kind: &str) {
    if let Some(task) = bus_task {
        task.abort();
        let _ = task.await;
    }
    let pipe_for_stop = pipeline.clone();
    let res = tokio::time::timeout(
        PIPELINE_STOP_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let _ = pipe_for_stop.set_state(gst::State::Null);
            let _ = pipe_for_stop.state(gst::ClockTime::from_seconds(2));
        }),
    )
    .await;
    if res.is_err() {
        warn!("{kind} pipeline did not reach NULL within {PIPELINE_STOP_TIMEOUT:?}");
    }
}

/// Linear, immutable video capture + encoding pipeline (`Standby <-> Live`).
/// Parameters never change while `PLAYING`; stopping returns viewers to `Standby`
/// on the same persistent ticket so a fresh pipeline starts cleanly.
pub struct VideoPipeline {
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    encoder_info: DiscoveredEncoder,
    appsink: AppSink,
    forwarder: Arc<VideoFrameForwarder>,
    bus_task: Option<JoinHandle<()>>,
    stopped: bool,
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            if let Some(task) = self.bus_task.take() {
                task.abort();
            }
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }
}

impl VideoPipeline {
    pub fn start(
        capture: VideoCaptureSource,
        params: &VideoParams,
        tx: mpsc::Sender<EncodedVideoFrame>,
        pli_notify: Arc<Notify>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self, PipelineError> {
        gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
        let registry =
            EncoderRegistry::discover().map_err(|e| PipelineError::Init(e.to_string()))?;
        let enc_info = registry
            .resolve(params.codec, params.encoder_factory.as_deref())
            .cloned()
            .ok_or(PipelineError::NoEncoder(params.codec))?;

        let is_synthetic = capture.is_synthetic();
        let (src, pw_fd) = capture.into_element_and_fd()?;
        let pipeline = gst::Pipeline::new();

        let queue = gst::ElementFactory::make("queue")
            .property("max-size-buffers", VIDEO_PRE_ENC_QUEUE_BUFFERS)
            .property("max-size-bytes", 0u32)
            .property("max-size-time", 0u64)
            .property_from_str("leaky", "downstream")
            .build()
            .map_err(|e| PipelineError::Element {
                element: "queue",
                reason: e.to_string(),
            })?;

        let videorate = if gst::ElementFactory::find("videorate").is_some() {
            Some(
                gst::ElementFactory::make("videorate")
                    .property("drop-only", true)
                    .property("max-rate", u32_to_i32_clamped(params.fps.max(1)))
                    .build()
                    .map_err(|e| PipelineError::Element {
                        element: "videorate",
                        reason: e.to_string(),
                    })?,
            )
        } else {
            None
        };

        let va_postproc = enc_info
            .va_postproc_factory
            .as_deref()
            .and_then(|name| gst::ElementFactory::make(name).build().ok());
        let encoder_uses_va_caps = va_postproc.is_some();

        let (convert, scale) = if let Some(vp) = va_postproc {
            (vp, None)
        } else {
            let vc = gst::ElementFactory::make("videoconvert")
                .build()
                .map_err(|e| PipelineError::Element {
                    element: "videoconvert",
                    reason: e.to_string(),
                })?;
            let vs = gst::ElementFactory::find("videoscale")
                .and_then(|_| gst::ElementFactory::make("videoscale").build().ok());
            (vc, vs)
        };

        let (enc_min_w, enc_min_h) = encoder_min_dims(params.codec);
        let (enc_max_w, enc_max_h) = encoder_max_dims(params.codec);
        let max_w = params.max_width.clamp(enc_min_w, enc_max_w);
        let max_h = params.max_height.clamp(enc_min_h, enc_max_h);
        let target_dims = fit_even_dimensions(params.src_width, params.src_height, max_w, max_h)
            .map(|(w, h)| clamp_even_dims(w, h, (enc_min_w, enc_min_h), (max_w, max_h)));
        let fallback_w = target_dims.map_or(max_w, |d| d.0);
        let fallback_h = target_dims.map_or(max_h, |d| d.1);

        let va_postproc_kind = if encoder_uses_va_caps {
            VaPostproc::Present
        } else {
            VaPostproc::Absent
        };
        let source_kind = if is_synthetic {
            CaptureSourceKind::Synthetic
        } else {
            CaptureSourceKind::Live
        };
        let raw_caps = build_raw_video_caps_for_format(
            target_dims,
            (enc_min_w, enc_min_h),
            (max_w, max_h),
            params.fps,
            enc_info.raw_format,
            va_postproc_kind,
            source_kind,
        )?;
        let raw_capsfilter = gst::ElementFactory::make("capsfilter")
            .property("caps", raw_caps)
            .build()
            .map_err(|e| PipelineError::Element {
                element: "capsfilter",
                reason: e.to_string(),
            })?;

        let vulkan_upload = if enc_info.kind == EncoderBackendKind::Vulkan
            && gst::ElementFactory::find("vulkanupload").is_some()
        {
            gst::ElementFactory::make("vulkanupload").build().ok()
        } else {
            None
        };

        let key_int_max = compute_key_int_max(params.fps);
        let bitrate_kbps = params
            .bitrate_kbps
            .clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
        let effective_rc = enc_info.effective_rate_control(params.rate_control);
        let effective_qp = params.qp.or_else(|| enc_info.default_qp()).unwrap_or(
            if params.codec == VideoCodec::Av1 {
                128
            } else {
                26
            },
        );

        let encoder = gst::ElementFactory::make(&enc_info.factory_name)
            .build()
            .map_err(|e| PipelineError::Element {
                element: "encoder",
                reason: format!("{}: {e}", enc_info.factory_name),
            })?;

        set_int_or_uint_prop(&encoder, "b-frames", 0);
        if encoder.has_property("aud") {
            encoder.set_property("aud", false);
        }
        set_int_or_uint_prop(&encoder, "key-int-max", u64::from(key_int_max));
        set_int_or_uint_prop(&encoder, "idr-period", u64::from(key_int_max));
        set_int_or_uint_prop(&encoder, "keyframe-max-dist", u64::from(key_int_max));
        set_int_or_uint_prop(&encoder, "intra-period-length", u64::from(key_int_max));
        if enc_info.factory_name == "svtav1enc" {
            set_enum_or_flags_nick_checked(&encoder, "intra-refresh-type", "IDR");
        }
        if enc_info.factory_name == "vp9enc" {
            set_int_or_uint_prop(&encoder, "deadline", 1);
            set_int_or_uint_prop(&encoder, "lag-in-frames", 0);
        }
        if enc_info.factory_name == "av1enc" {
            set_int_or_uint_prop(&encoder, "lag-in-frames", 0);
        }
        if matches!(enc_info.factory_name.as_str(), "x264enc" | "x265enc") {
            set_enum_or_flags_nick_checked(&encoder, "tune", "zerolatency");
        }

        apply_rate_state(
            &encoder,
            &enc_info,
            effective_rc,
            bitrate_kbps,
            effective_qp,
        );
        if let Some(speed) = params.speed_preset.or_else(|| enc_info.default_speed()) {
            apply_encoder_speed(&encoder, &enc_info, speed);
        }

        let (parser, out_caps) = match params.codec {
            VideoCodec::Av1 => (
                gst::ElementFactory::make("av1parse").build().map_err(|e| {
                    PipelineError::Element {
                        element: "av1parse",
                        reason: e.to_string(),
                    }
                })?,
                gst::Caps::builder("video/x-av1")
                    .field("stream-format", "obu-stream")
                    .field("alignment", "tu")
                    .build(),
            ),
            VideoCodec::H264 => (
                gst::ElementFactory::make("h264parse")
                    .property("config-interval", -1i32)
                    .build()
                    .map_err(|e| PipelineError::Element {
                        element: "h264parse",
                        reason: e.to_string(),
                    })?,
                gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build(),
            ),
            VideoCodec::H265 => (
                gst::ElementFactory::make("h265parse")
                    .property("config-interval", -1i32)
                    .build()
                    .map_err(|e| PipelineError::Element {
                        element: "h265parse",
                        reason: e.to_string(),
                    })?,
                gst::Caps::builder("video/x-h265")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build(),
            ),
            VideoCodec::Vp9 => (
                gst::ElementFactory::make("vp9parse").build().map_err(|e| {
                    PipelineError::Element {
                        element: "vp9parse",
                        reason: e.to_string(),
                    }
                })?,
                gst::Caps::builder("video/x-vp9").build(),
            ),
        };

        let out_capsfilter = gst::ElementFactory::make("capsfilter")
            .property("caps", out_caps)
            .build()
            .map_err(|e| PipelineError::Element {
                element: "capsfilter",
                reason: e.to_string(),
            })?;

        let appsink = AppSink::builder()
            .name("video_sink")
            .sync(false)
            .max_buffers(VIDEO_APPSINK_MAX_BUFFERS)
            .drop(true)
            .build();
        appsink.set_property("async", false);

        let mut elems: Vec<&gst::Element> = vec![&src, &queue];
        if let Some(ref vr) = videorate {
            elems.push(vr);
        }
        elems.push(&convert);
        if let Some(ref vs) = scale {
            elems.push(vs);
        }
        elems.push(&raw_capsfilter);
        if let Some(ref vu) = vulkan_upload {
            elems.push(vu);
        }
        elems.extend([&encoder, &parser, &out_capsfilter, appsink.upcast_ref()]);

        pipeline.add_many(&elems).map_err(|e| PipelineError::Link {
            kind: "video",
            reason: e.to_string(),
        })?;
        gst::Element::link_many(&elems).map_err(|e| PipelineError::Link {
            kind: "video",
            reason: e.to_string(),
        })?;

        // Commit single-use OwnedFd to pipewiresrc only after full pipeline link succeeds.
        if let Some(fd) = pw_fd {
            src.set_property("fd", fd.into_raw_fd());
        }

        let forwarder = Arc::new(VideoFrameForwarder::new(tx, pli_notify));
        let fwd_cb = Arc::clone(&forwarder);
        let pts_tracker = MonotonicPtsTracker::new();
        let cached_av1_seq: Mutex<Option<Vec<u8>>> = Mutex::new(None);
        let cached_codec_str: Mutex<String> =
            Mutex::new(params.codec.default_codec_string().to_string());
        let codec = params.codec;
        let session_epoch = params.session_epoch;

        appsink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let raw = map.as_slice();
                    let is_keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let raw_pts_us = buffer.pts().map_or(0, gst::ClockTime::useconds);
                    let pts_us = pts_tracker.map_pts(raw_pts_us);

                    let (width, height) = sample.caps().and_then(|c| c.structure(0)).map_or(
                        (fallback_w, fallback_h),
                        |s| {
                            let w = s
                                .get::<i32>("width")
                                .ok()
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(fallback_w);
                            let h = s
                                .get::<i32>("height")
                                .ok()
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(fallback_h);
                            (w, h)
                        },
                    );

                    let data = match codec {
                        VideoCodec::Av1 => {
                            if let Some(seq) = extract_av1_sequence_header(raw) {
                                if let Some(cs) = av1_codec_string_from_obu(raw) {
                                    *cached_codec_str
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) = cs;
                                }
                                *cached_av1_seq
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(seq);
                                Bytes::copy_from_slice(raw)
                            } else if is_keyframe {
                                let seq_guard = cached_av1_seq
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if let Some(ref seq) = *seq_guard
                                    && let Some(patched) = ensure_av1_sequence_header(raw, seq)
                                {
                                    Bytes::from(patched)
                                } else {
                                    Bytes::copy_from_slice(raw)
                                }
                            } else {
                                Bytes::copy_from_slice(raw)
                            }
                        }
                        VideoCodec::H264 => {
                            if is_keyframe && let Some(cs) = h264_codec_string_from_annexb(raw) {
                                *cached_codec_str
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = cs;
                            }
                            Bytes::copy_from_slice(raw)
                        }
                        VideoCodec::H265 => {
                            if is_keyframe && let Some(cs) = h265_codec_string_from_annexb(raw) {
                                *cached_codec_str
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = cs;
                            }
                            Bytes::copy_from_slice(raw)
                        }
                        VideoCodec::Vp9 => Bytes::copy_from_slice(raw),
                    };

                    let codec_string = cached_codec_str
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    let frame = EncodedVideoFrame {
                        codec,
                        session_epoch,
                        is_keyframe,
                        pts_us,
                        width,
                        height,
                        codec_string,
                        data,
                    };
                    if fwd_cb.forward(frame) {
                        Ok(gst::FlowSuccess::Ok)
                    } else {
                        Err(gst::FlowError::Eos)
                    }
                })
                .build(),
        );

        let bus_task =
            spawn_bus_watcher(&pipeline, PipelineSource::Video { session_epoch }, event_tx);

        pipeline.set_state(gst::State::Playing).map_err(|e| {
            if let Some(ref task) = bus_task {
                task.abort();
            }
            let _ = pipeline.set_state(gst::State::Null);
            PipelineError::StateChange {
                kind: "video",
                reason: e.to_string(),
            }
        })?;

        info!(
            "Started linear video pipeline: {} ({}) epoch={}",
            enc_info.factory_name,
            params.codec.display_name(),
            session_epoch.0
        );

        Ok(Self {
            pipeline,
            encoder,
            encoder_info: enc_info,
            appsink,
            forwarder,
            bus_task,
            stopped: false,
        })
    }

    pub const fn encoder_info(&self) -> &DiscoveredEncoder {
        &self.encoder_info
    }

    pub fn needs_keyframe(&self) -> bool {
        self.forwarder.needs_keyframe()
    }

    /// Request an upstream keyframe. Returns `true` if the event was accepted.
    /// Uses `push_event` on the sink pad (upstream direction) and falls back to
    /// `src_pad.send_event` only if the sink pad did not accept it.
    pub fn force_keyframe(&self) -> bool {
        let ev = UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        if let Some(sink_pad) = self.appsink.static_pad("sink")
            && sink_pad.push_event(ev.clone())
        {
            return true;
        }
        if let Some(src_pad) = self.encoder.static_pad("src") {
            return src_pad.send_event(ev);
        }
        false
    }

    pub async fn stop(mut self) {
        self.stopped = true;
        let bus_task = self.bus_task.take();
        stop_gst_pipeline(self.pipeline.clone(), bus_task, "video").await;
    }
}

pub fn make_pipewire_audio_src_for_target(
    capture_node_name: &str,
    target: Option<&AudioTargetSpec>,
) -> Result<gst::Element, PipelineError> {
    gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
    let mut props = gst::Structure::builder("props")
        .field("node.name", capture_node_name)
        .field("media.name", "QuicStreamer Audio Capture")
        .field("media.type", "Audio")
        .field("media.category", "Capture")
        .field("media.role", "Music")
        .field("node.latency", "512/48000");
    let mut builder = gst::ElementFactory::make("pipewiresrc")
        .property("do-timestamp", true)
        .property("autoconnect", true)
        .property("min-buffers", 8i32);
    match target {
        None => {
            props = props.field("stream.capture.sink", true);
        }
        Some(t) => {
            props = props.field("node.dont-fallback", true);
            if t.capture_sink {
                props = props.field("stream.capture.sink", true);
            }
            builder = builder.property("target-object", t.target_object.as_str());
        }
    }
    builder
        .property("stream-properties", props.build())
        .build()
        .map_err(|e| PipelineError::Element {
            element: "pipewiresrc (audio)",
            reason: e.to_string(),
        })
}

pub fn make_opus_enc(
    bitrate_bps: u32,
    frame_ms: OpusFrameMs,
) -> Result<gst::Element, PipelineError> {
    gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
    let clamped_br =
        u32_to_i32_clamped(bitrate_bps.clamp(MIN_AUDIO_BITRATE_BPS, MAX_AUDIO_BITRATE_BPS));
    gst::ElementFactory::make("opusenc")
        .property("bitrate", clamped_br)
        .property_from_str("frame-size", frame_ms.gst_nick())
        .property("inband-fec", true)
        .property("packet-loss-percentage", 5i32)
        .property_from_str("audio-type", "generic")
        .property("perfect-timestamp", true)
        .property("tolerance", 200_000_000i64)
        .build()
        .map_err(|e| PipelineError::Element {
            element: "opusenc",
            reason: e.to_string(),
        })
}

pub fn make_audio_mixer(frame_ms: OpusFrameMs) -> Result<gst::Element, PipelineError> {
    gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
    gst::ElementFactory::make("audiomixer")
        .property("force-live", true)
        .property("latency", 40_000_000u64)
        .property("ignore-inactive-pads", true)
        .property(
            "output-buffer-duration",
            u64::from(frame_ms.as_u16()).saturating_mul(1_000_000u64),
        )
        .build()
        .map_err(|e| PipelineError::Element {
            element: "audiomixer",
            reason: e.to_string(),
        })
}

/// Linear Opus audio capture + encoding pipeline.
pub struct AudioPipeline {
    pipeline: gst::Pipeline,
    opus_bitrate_bps: u32,
    bus_task: Option<JoinHandle<()>>,
    stopped: bool,
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            if let Some(task) = self.bus_task.take() {
                task.abort();
            }
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }
}

impl AudioPipeline {
    pub fn from_pipewire(
        capture_node_name: &str,
        selection: &AudioSelection,
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
        session_epoch: SessionEpoch,
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self, PipelineError> {
        match selection {
            AudioSelection::DefaultSinkMonitor => {
                let src = make_pipewire_audio_src_for_target(capture_node_name, None)?;
                Self::build_with_sources(
                    vec![src],
                    bitrate_bps,
                    frame_ms,
                    session_epoch,
                    tx,
                    event_tx,
                )
            }
            AudioSelection::Targets(targets) if !targets.is_empty() => {
                let mut srcs = Vec::with_capacity(targets.len());
                for (idx, target) in targets.iter().enumerate() {
                    let node_name = if targets.len() == 1 {
                        capture_node_name.to_string()
                    } else {
                        format!("{capture_node_name}-{idx}")
                    };
                    srcs.push(make_pipewire_audio_src_for_target(
                        &node_name,
                        Some(target),
                    )?);
                }
                Self::build_with_sources(srcs, bitrate_bps, frame_ms, session_epoch, tx, event_tx)
            }
            AudioSelection::Targets(_) | AudioSelection::Disabled => Err(
                PipelineError::InvalidConfig("audio selection is disabled or empty"),
            ),
        }
    }

    pub fn synthetic(
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
        session_epoch: SessionEpoch,
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self, PipelineError> {
        gst::init().map_err(|e| PipelineError::Init(e.to_string()))?;
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("samplesperbuffer", 960i32)
            .build()
            .map_err(|e| PipelineError::Element {
                element: "audiotestsrc",
                reason: e.to_string(),
            })?;
        Self::build_with_sources(
            vec![src],
            bitrate_bps,
            frame_ms,
            session_epoch,
            tx,
            event_tx,
        )
    }

    fn build_with_sources(
        srcs: Vec<gst::Element>,
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
        session_epoch: SessionEpoch,
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self, PipelineError> {
        if srcs.is_empty() {
            return Err(PipelineError::InvalidConfig(
                "audio pipeline requires at least one source",
            ));
        }
        let pipeline = gst::Pipeline::new();
        let audio_caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build();
        let opusenc = make_opus_enc(bitrate_bps, frame_ms)?;
        let clamped_br =
            u32::try_from(opusenc.property::<i32>("bitrate").max(0)).unwrap_or(bitrate_bps);
        let appsink = AppSink::builder()
            .name("audio_sink")
            .sync(false)
            .max_buffers(AUDIO_APPSINK_MAX_BUFFERS)
            .drop(true)
            .build();
        appsink.set_property("async", false);

        if srcs.len() == 1 {
            let Some(src) = srcs.into_iter().next() else {
                return Err(PipelineError::InvalidConfig("missing audio source"));
            };
            let queue = gst::ElementFactory::make("queue")
                .property("max-size-buffers", 0u32)
                .property("max-size-bytes", 0u32)
                .property("max-size-time", 200_000_000u64)
                .property_from_str("leaky", "downstream")
                .build()
                .map_err(|e| PipelineError::Element {
                    element: "queue",
                    reason: e.to_string(),
                })?;
            let convert = gst::ElementFactory::make("audioconvert")
                .build()
                .map_err(|e| PipelineError::Element {
                    element: "audioconvert",
                    reason: e.to_string(),
                })?;
            let resample = gst::ElementFactory::make("audioresample")
                .build()
                .map_err(|e| PipelineError::Element {
                    element: "audioresample",
                    reason: e.to_string(),
                })?;
            let capsfilter = gst::ElementFactory::make("capsfilter")
                .property("caps", audio_caps)
                .build()
                .map_err(|e| PipelineError::Element {
                    element: "capsfilter",
                    reason: e.to_string(),
                })?;
            pipeline
                .add_many([
                    &src,
                    &queue,
                    &convert,
                    &resample,
                    &capsfilter,
                    &opusenc,
                    appsink.upcast_ref(),
                ])
                .map_err(|e| PipelineError::Link {
                    kind: "audio",
                    reason: e.to_string(),
                })?;
            gst::Element::link_many([
                &src,
                &queue,
                &convert,
                &resample,
                &capsfilter,
                &opusenc,
                appsink.upcast_ref(),
            ])
            .map_err(|e| PipelineError::Link {
                kind: "audio",
                reason: e.to_string(),
            })?;
        } else {
            let mixer = make_audio_mixer(frame_ms)?;
            let out_convert = gst::ElementFactory::make("audioconvert")
                .build()
                .map_err(|e| PipelineError::Element {
                    element: "audioconvert",
                    reason: e.to_string(),
                })?;
            let out_caps = gst::ElementFactory::make("capsfilter")
                .property("caps", audio_caps.clone())
                .build()
                .map_err(|e| PipelineError::Element {
                    element: "capsfilter",
                    reason: e.to_string(),
                })?;
            pipeline
                .add_many([
                    &mixer,
                    &out_convert,
                    &out_caps,
                    &opusenc,
                    appsink.upcast_ref(),
                ])
                .map_err(|e| PipelineError::Link {
                    kind: "audio-mixer",
                    reason: e.to_string(),
                })?;
            gst::Element::link_many([
                &mixer,
                &out_convert,
                &out_caps,
                &opusenc,
                appsink.upcast_ref(),
            ])
            .map_err(|e| PipelineError::Link {
                kind: "audio-mixer",
                reason: e.to_string(),
            })?;

            for src in srcs {
                let queue = gst::ElementFactory::make("queue")
                    .property("max-size-buffers", 0u32)
                    .property("max-size-bytes", 0u32)
                    .property("max-size-time", 200_000_000u64)
                    .property_from_str("leaky", "downstream")
                    .build()
                    .map_err(|e| PipelineError::Element {
                        element: "queue",
                        reason: e.to_string(),
                    })?;
                let convert = gst::ElementFactory::make("audioconvert")
                    .build()
                    .map_err(|e| PipelineError::Element {
                        element: "audioconvert",
                        reason: e.to_string(),
                    })?;
                let resample = gst::ElementFactory::make("audioresample")
                    .build()
                    .map_err(|e| PipelineError::Element {
                        element: "audioresample",
                        reason: e.to_string(),
                    })?;
                let caps = gst::ElementFactory::make("capsfilter")
                    .property("caps", audio_caps.clone())
                    .build()
                    .map_err(|e| PipelineError::Element {
                        element: "capsfilter",
                        reason: e.to_string(),
                    })?;
                pipeline
                    .add_many([&src, &queue, &convert, &resample, &caps])
                    .map_err(|e| PipelineError::Link {
                        kind: "audio-branch",
                        reason: e.to_string(),
                    })?;
                gst::Element::link_many([&src, &queue, &convert, &resample, &caps]).map_err(
                    |e| PipelineError::Link {
                        kind: "audio-branch",
                        reason: e.to_string(),
                    },
                )?;
                let src_pad = caps.static_pad("src").ok_or(PipelineError::InvalidConfig(
                    "audio branch capsfilter missing src pad",
                ))?;
                let mixer_sink = mixer
                    .request_pad_simple("sink_%u")
                    .ok_or(PipelineError::InvalidConfig("audiomixer refused sink pad"))?;
                src_pad.link(&mixer_sink).map_err(|e| PipelineError::Link {
                    kind: "audio-branch",
                    reason: e.to_string(),
                })?;
            }
        }

        let pts_tracker = MonotonicPtsTracker::new();
        appsink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let raw_pts_us = buffer.pts().map_or(0, gst::ClockTime::useconds);
                    let pts_us = pts_tracker.map_pts(raw_pts_us);
                    let frame = EncodedAudioFrame {
                        session_epoch,
                        pts_us,
                        data: Bytes::copy_from_slice(map.as_slice()),
                    };
                    match tx.try_send(frame) {
                        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {
                            Ok(gst::FlowSuccess::Ok)
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => Err(gst::FlowError::Eos),
                    }
                })
                .build(),
        );

        let bus_task =
            spawn_bus_watcher(&pipeline, PipelineSource::Audio { session_epoch }, event_tx);

        pipeline.set_state(gst::State::Playing).map_err(|e| {
            if let Some(ref task) = bus_task {
                task.abort();
            }
            let _ = pipeline.set_state(gst::State::Null);
            PipelineError::StateChange {
                kind: "audio",
                reason: e.to_string(),
            }
        })?;

        Ok(Self {
            pipeline,
            opus_bitrate_bps: clamped_br,
            bus_task,
            stopped: false,
        })
    }

    pub const fn bitrate_bps(&self) -> u32 {
        self.opus_bitrate_bps
    }

    pub async fn stop(mut self) {
        self.stopped = true;
        let bus_task = self.bus_task.take();
        stop_gst_pipeline(self.pipeline.clone(), bus_task, "audio").await;
    }
}

#[cfg(test)]
mod tests;
