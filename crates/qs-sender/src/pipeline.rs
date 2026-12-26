use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use futures::StreamExt;
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use gstreamer_video::UpstreamForceKeyUnitEvent;
use qs_proto::{
    VideoCodec, VideoConfig, av1_codec_string_from_obu, ensure_av1_sequence_header,
    extract_av1_sequence_header, h264_codec_string_from_annexb, h265_codec_string_from_annexb,
};
use tokio::sync::{Notify, mpsc};
use tracing::{debug, info, warn};

use crate::audio_pw::{AudioSelection, AudioTargetSpec};
use crate::config::{
    MAX_AUDIO_BITRATE_BPS, MAX_AV1_HEIGHT, MAX_AV1_WIDTH, MAX_H264_DIM, MIN_AUDIO_BITRATE_BPS,
    OpusFrameMs, RateControlMode,
};
use crate::encoder::{
    BitrateSpec, BitrateUnit, DiscoveredEncoder, EncoderBackendKind, EncoderRegistry, QpProps,
    RateControlStrategy, SpeedPresetKind, SpeedPresetSpec,
};

const PIPELINE_STOP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineSource {
    Video { generation: u64 },
    Audio { generation: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveUpdate {
    Applied,
    Deferred,
    NeedsRebuild,
}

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

#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub codec: VideoCodec,
    pub codec_generation: u64,
    pub is_keyframe: bool,
    pub pts_us: u64,
    pub width: u32,
    pub height: u32,
    pub codec_string: String,
    pub data: Bytes,
}

#[derive(Debug, Clone)]
pub struct EncodedAudioFrame {
    pub pts_us: u64,
    pub data: Bytes,
}

#[derive(Debug, Clone)]
pub struct VideoParams {
    pub codec: VideoCodec,
    pub codec_generation: u64,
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

/// Safe `key-int-max` clamped to GStreamer VA encoder range (`0..=1024`).
pub fn compute_key_int_max(fps: u32) -> u32 {
    fps.saturating_mul(5).clamp(30, 1024)
}

/// Encoder hardware resolution limits.
pub fn encoder_max_dims(codec: VideoCodec) -> (u32, u32) {
    match codec {
        VideoCodec::Av1 | VideoCodec::H265 => (MAX_AV1_WIDTH, MAX_AV1_HEIGHT),
        VideoCodec::H264 | VideoCodec::Vp9 => (MAX_H264_DIM, MAX_H264_DIM),
    }
}

/// Compute even output dimensions fitting within `(max_w, max_h)` while preserving aspect ratio.
pub fn fit_even_dimensions(
    src_w: Option<u32>,
    src_h: Option<u32>,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32)> {
    let (sw, sh) = match (src_w, src_h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w as f64, h as f64),
        _ => return None,
    };
    let mw = max_w.max(128);
    let mh = max_h.max(128);
    let scale = (mw as f64 / sw).min(mh as f64 / sh).min(1.0);
    let mut ow = ((sw * scale).round() as u32).clamp(128, mw);
    let mut oh = ((sh * scale).round() as u32).clamp(128, mh);
    ow &= !1;
    oh &= !1;
    Some((ow, oh))
}

fn apply_dim_field(
    s: gst::structure::Builder,
    name: &str,
    fixed: Option<u32>,
    max_val: u32,
) -> gst::structure::Builder {
    if let Some(v) = fixed {
        s.field(name, v as i32)
    } else {
        let hi = max_val.max(128) as i32;
        if hi <= 128 {
            s.field(name, 128i32)
        } else {
            s.field(name, gst::IntRange::new(128, hi))
        }
    }
}

/// Build raw video caps allowing zero-copy `memory:VAMemory` negotiation with a
/// fallback system-memory structure, using `IntRange` when portal omits `size`
/// (and scalar `128` when `max <= 128` since GStreamer `IntRange` requires `min < max`).
pub fn build_raw_video_caps_for_format(
    target_dims: Option<(u32, u32)>,
    max_dims: (u32, u32),
    fps: u32,
    format: &str,
    has_vapostproc: bool,
    is_synthetic: bool,
) -> gst::Caps {
    let make_struct = |with_va: bool| {
        let mut s = gst::Structure::builder("video/x-raw").field("format", format);
        s = apply_dim_field(s, "width", target_dims.map(|d| d.0), max_dims.0);
        s = apply_dim_field(s, "height", target_dims.map(|d| d.1), max_dims.1);
        if is_synthetic {
            s = s.field("framerate", gst::Fraction::new(fps.max(1) as i32, 1));
        }
        let built = s.build();
        if with_va {
            (built, gst::CapsFeatures::new(["memory:VAMemory"]))
        } else {
            (built, gst::CapsFeatures::new_empty())
        }
    };

    let mut caps = gst::Caps::new_empty();
    let caps_mut = caps.get_mut().unwrap();
    if has_vapostproc && !is_synthetic {
        let (s_va, f_va) = make_struct(true);
        caps_mut.append_structure_full(s_va, Some(f_va));
    }
    let (s_sys, f_sys) = make_struct(false);
    caps_mut.append_structure_full(s_sys, Some(f_sys));
    caps
}

pub fn build_raw_video_caps(
    target_dims: Option<(u32, u32)>,
    max_dims: (u32, u32),
    fps: u32,
    has_vapostproc: bool,
    is_synthetic: bool,
) -> gst::Caps {
    build_raw_video_caps_for_format(
        target_dims,
        max_dims,
        fps,
        "NV12",
        has_vapostproc,
        is_synthetic,
    )
}

/// Non-blocking coded-frame forwarder that repairs inter-frame reference chains
/// after overflow by gating delta frames and signaling the outer loop to force a keyframe.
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

    /// Returns `false` once downstream has closed so the appsink can stop gracefully.
    pub fn forward(&self, frame: EncodedVideoFrame) -> bool {
        if self.downstream_closed.load(Ordering::Acquire) {
            return false;
        }
        if self.needs_keyframe.load(Ordering::Acquire) && !frame.is_keyframe {
            return true;
        }
        match self.tx.try_send(frame) {
            Ok(()) => {
                self.needs_keyframe.store(false, Ordering::Release);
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

fn start_pipeline(pipeline: &gst::Pipeline, label: &str) -> Result<()> {
    if let Err(err) = pipeline.set_state(gst::State::Playing) {
        let mut details = Vec::new();
        if let Some(bus) = pipeline.bus() {
            while let Some(msg) =
                bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Warning])
            {
                let src = msg
                    .src()
                    .map(|s| s.name().to_string())
                    .unwrap_or_else(|| "unknown".into());
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        let dbg = e.debug().unwrap_or_default();
                        details.push(format!("error from {src}: {} ({dbg})", e.error()));
                    }
                    gst::MessageView::Warning(w) => {
                        let dbg = w.debug().unwrap_or_default();
                        details.push(format!("warning from {src}: {} ({dbg})", w.error()));
                    }
                    _ => {}
                }
            }
        }
        let _ = pipeline.set_state(gst::State::Null);
        if details.is_empty() {
            return Err(anyhow!("failed to start {label} pipeline: {err}"));
        }
        return Err(anyhow!(
            "failed to start {label} pipeline: {err}; {}",
            details.join(" | ")
        ));
    }
    Ok(())
}

enum BusSource {
    Video(Arc<AtomicU64>),
    Audio(u64),
}

impl BusSource {
    fn snapshot(&self) -> PipelineSource {
        match self {
            Self::Video(generation) => PipelineSource::Video {
                generation: generation.load(Ordering::Acquire),
            },
            Self::Audio(generation) => PipelineSource::Audio {
                generation: *generation,
            },
        }
    }
}

fn spawn_bus_watcher(
    pipeline: &gst::Pipeline,
    source: BusSource,
    event_tx: mpsc::Sender<PipelineEvent>,
) -> Option<tokio::task::JoinHandle<()>> {
    let bus = pipeline.bus()?;
    Some(tokio::spawn(async move {
        let mut stream = bus.stream();
        while let Some(msg) = stream.next().await {
            match msg.view() {
                gst::MessageView::Error(err) => {
                    let debug_str = err.debug().unwrap_or_default();
                    let _ = event_tx
                        .send(PipelineEvent::Error {
                            source: source.snapshot(),
                            message: format!("{} ({})", err.error(), debug_str),
                        })
                        .await;
                    break;
                }
                gst::MessageView::Eos(_) => {
                    let _ = event_tx
                        .send(PipelineEvent::Eos {
                            source: source.snapshot(),
                        })
                        .await;
                    break;
                }
                _ => {}
            }
        }
    }))
}

pub fn encoder_factory_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Av1 => "vaav1enc",
        VideoCodec::H264 => "vah264enc",
        VideoCodec::H265 => "vah265enc",
        VideoCodec::Vp9 => "vp9enc",
    }
}

pub fn has_encoder_for(codec: VideoCodec) -> Result<bool> {
    let reg = EncoderRegistry::discover()?;
    Ok(reg.has_codec(codec))
}

pub fn make_pipewire_video_src(node_id: u32, keepalive_ms: i32) -> Result<gst::Element> {
    gst::init().context("failed to initialize GStreamer")?;
    gst::ElementFactory::make("pipewiresrc")
        .property("path", node_id.to_string())
        .property("do-timestamp", true)
        .property("keepalive-time", keepalive_ms)
        .build()
        .context("failed to create pipewiresrc")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SvtAv1RateProps {
    target_bitrate: u32,
    max_bitrate: u32,
    crf: i32,
}

fn compute_svtav1_rate_props(mode: RateControlMode, bitrate_kbps: u32, qp: u32) -> SvtAv1RateProps {
    let br = bitrate_kbps.clamp(100, 100_000);
    match mode {
        // SVT-AV1 v3.1.2 rejects CBR in random-access mode and rejects non-zero
        // `max-bitrate` outside CRF mode, so target-bitrate VBR keeps `max-bitrate = 0`.
        RateControlMode::Vbr | RateControlMode::Cbr => SvtAv1RateProps {
            target_bitrate: br,
            max_bitrate: 0,
            crf: -1,
        },
        RateControlMode::Cqp => SvtAv1RateProps {
            target_bitrate: 0,
            max_bitrate: 0,
            crf: qp.clamp(1, 63) as i32,
        },
        RateControlMode::Qvbr => SvtAv1RateProps {
            target_bitrate: 0,
            max_bitrate: br,
            crf: qp.clamp(1, 63) as i32,
        },
    }
}

fn apply_svtav1_props(encoder: &gst::Element, props: SvtAv1RateProps) {
    if encoder.has_property("crf") {
        encoder.set_property("crf", props.crf);
    }
    if encoder.has_property("target-bitrate") {
        encoder.set_property("target-bitrate", props.target_bitrate);
    }
    if encoder.has_property("max-bitrate") {
        encoder.set_property("max-bitrate", props.max_bitrate);
    }
}

fn set_int_or_uint_prop(elem: &gst::Element, prop: &str, value: u64) {
    let Some(pspec) = elem.find_property(prop) else {
        return;
    };
    if let Ok(u) = pspec.clone().downcast::<glib::ParamSpecUInt>() {
        let clamped = value.clamp(u64::from(u.minimum()), u64::from(u.maximum())) as u32;
        elem.set_property(prop, clamped);
    } else if let Ok(i) = pspec.clone().downcast::<glib::ParamSpecInt>() {
        let min = i.minimum().max(0) as u64;
        let max = i.maximum().max(0) as u64;
        let clamped = value.clamp(min, max) as i32;
        elem.set_property(prop, clamped);
    } else if let Ok(u) = pspec.clone().downcast::<glib::ParamSpecUInt64>() {
        elem.set_property(prop, value.clamp(u.minimum(), u.maximum()));
    } else if let Ok(i) = pspec.clone().downcast::<glib::ParamSpecInt64>() {
        let min = i.minimum().max(0) as u64;
        let max = i.maximum().max(0) as u64;
        elem.set_property(prop, value.clamp(min, max) as i64);
    }
}

pub(crate) fn compute_bitrate_value(spec: &BitrateSpec, kbps: u32) -> u64 {
    let raw = match spec.unit {
        BitrateUnit::Kbps => u64::from(kbps),
        BitrateUnit::Bps => u64::from(kbps).saturating_mul(1_000),
    };
    let capped = if spec.signed {
        raw.min(i32::MAX as u64)
    } else {
        raw
    };
    capped.clamp(u64::from(spec.min), u64::from(spec.max))
}

pub(crate) fn resolve_speed_enum_nick(spec: &SpeedPresetSpec, val: u32) -> Option<&str> {
    let clamped = val.clamp(spec.min, spec.max) as i32;
    match &spec.kind {
        SpeedPresetKind::Enum(evs) => evs
            .iter()
            .find(|(v, _)| *v == clamped)
            .map(|(_, nick)| nick.as_str()),
        SpeedPresetKind::Numeric => None,
    }
}

pub(crate) fn can_apply_rate_control_live(info: &DiscoveredEncoder, mode: RateControlMode) -> bool {
    if !info.supports_rate_control(mode) || !info.rate_control_live {
        return false;
    }
    if mode.uses_bitrate() && !info.bitrate_is_live() {
        return false;
    }
    if mode.uses_qp() && info.qp_spec.as_ref().is_some_and(|s| !s.live) {
        return false;
    }
    true
}

fn apply_bitrate_for_mode(
    encoder: &gst::Element,
    info: &DiscoveredEncoder,
    mode: RateControlMode,
    kbps: u32,
) {
    if !mode.uses_bitrate() {
        return;
    }
    let clamped = kbps.clamp(100, 2_048_000);
    if info.rc_strategy == RateControlStrategy::SvtAv1 {
        apply_svtav1_props(
            encoder,
            compute_svtav1_rate_props(mode, clamped, info.default_qp().unwrap_or(35)),
        );
    } else if let Some(ref spec) = info.bitrate_spec {
        let raw = compute_bitrate_value(spec, clamped);
        set_int_or_uint_prop(encoder, spec.property, raw);
    }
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

/// Apply combined `(rate_control, bitrate_kbps, qp)` state atomically so initial
/// pipeline creation and live `set_rate_control` transitions share one invariant.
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
                apply_bitrate_for_mode(encoder, info, mode, bitrate_kbps);
            }
            if mode.uses_qp() {
                apply_encoder_qp(encoder, info, mode, qp);
            }
        }
        RateControlStrategy::Fixed => {
            if mode.uses_bitrate() {
                apply_bitrate_for_mode(encoder, info, mode, bitrate_kbps);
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

pub struct VideoPipeline {
    pub codec: VideoCodec,
    pub codec_generation: u64,
    codec_generation_shared: Arc<AtomicU64>,
    pub fps: u32,
    pub encoder_info: DiscoveredEncoder,
    pub rate_control: RateControlMode,
    pub bitrate_kbps: u32,
    pub qp: u32,
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    appsink: AppSink,
    bus_task: Option<tokio::task::JoinHandle<()>>,
    stopped: bool,
}

impl VideoPipeline {
    pub fn from_pipewire(
        pw_fd: OwnedFd,
        node_id: u32,
        params: VideoParams,
        tx: mpsc::Sender<EncodedVideoFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
        pli_notify: Arc<Notify>,
    ) -> Result<Self> {
        let src = make_pipewire_video_src(node_id, 1000)?;
        Self::build_with_source(src, Some(pw_fd), params, tx, event_tx, pli_notify)
    }

    pub fn synthetic(
        params: VideoParams,
        tx: mpsc::Sender<EncodedVideoFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
        pli_notify: Arc<Notify>,
    ) -> Result<Self> {
        gst::init().context("failed to initialize GStreamer")?;
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .property_from_str("pattern", "ball")
            .build()
            .context("failed to create videotestsrc")?;
        Self::build_with_source(src, None, params, tx, event_tx, pli_notify)
    }

    fn build_with_source(
        src: gst::Element,
        pw_fd: Option<OwnedFd>,
        params: VideoParams,
        tx: mpsc::Sender<EncodedVideoFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
        pli_notify: Arc<Notify>,
    ) -> Result<Self> {
        let registry = EncoderRegistry::discover()?;
        let enc_info = registry
            .resolve(params.codec, params.encoder_factory.as_deref())
            .cloned()
            .ok_or_else(|| anyhow!("no GStreamer video encoder found for {:?}", params.codec))?;
        let is_synthetic = src.factory().is_some_and(|f| f.name() == "videotestsrc");
        let pipeline = gst::Pipeline::new();
        let queue = gst::ElementFactory::make("queue")
            .property("max-size-buffers", 2u32)
            .property_from_str("leaky", "downstream")
            .build()
            .context("failed to create queue")?;

        let videorate = if !is_synthetic && gst::ElementFactory::find("videorate").is_some() {
            Some(
                gst::ElementFactory::make("videorate")
                    .property("drop-only", true)
                    .property("max-rate", params.fps.max(1) as i32)
                    .build()
                    .context("failed to create videorate")?,
            )
        } else {
            None
        };

        let va_postproc = enc_info
            .va_postproc_factory
            .as_deref()
            .and_then(|name| gst::ElementFactory::make(name).build().ok());
        let has_vapostproc = va_postproc.is_some();

        let (convert, scale) = if let Some(vp) = va_postproc {
            (vp, None)
        } else {
            let vc = gst::ElementFactory::make("videoconvert")
                .build()
                .context("failed to create videoconvert")?;
            let vs = gst::ElementFactory::find("videoscale")
                .and_then(|_| gst::ElementFactory::make("videoscale").build().ok());
            (vc, vs)
        };

        let (enc_max_w, enc_max_h) = encoder_max_dims(params.codec);
        let max_w = params.max_width.clamp(128, enc_max_w);
        let max_h = params.max_height.clamp(128, enc_max_h);
        let target_dims = fit_even_dimensions(params.src_width, params.src_height, max_w, max_h);
        let fallback_w = target_dims.map(|d| d.0).unwrap_or(max_w);
        let fallback_h = target_dims.map(|d| d.1).unwrap_or(max_h);

        let raw_caps = build_raw_video_caps_for_format(
            target_dims,
            (max_w, max_h),
            params.fps,
            enc_info.raw_format,
            has_vapostproc,
            is_synthetic,
        );
        let raw_capsfilter = gst::ElementFactory::make("capsfilter")
            .property("caps", raw_caps)
            .build()
            .context("failed to create raw capsfilter")?;

        let vulkan_upload = if enc_info.kind == EncoderBackendKind::Vulkan
            && gst::ElementFactory::find("vulkanupload").is_some()
        {
            gst::ElementFactory::make("vulkanupload").build().ok()
        } else {
            None
        };

        let key_int_max = compute_key_int_max(params.fps);
        let bitrate_kbps = params.bitrate_kbps.clamp(100, 2_048_000);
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
            .with_context(|| format!("failed to create encoder {}", enc_info.factory_name))?;

        // Low-latency GOP & B-frame defaults tailored to each encoder family.
        set_int_or_uint_prop(&encoder, "b-frames", 0);
        if encoder.has_property("aud") {
            encoder.set_property("aud", false);
        }
        set_int_or_uint_prop(&encoder, "key-int-max", u64::from(key_int_max));
        set_int_or_uint_prop(&encoder, "idr-period", u64::from(key_int_max));
        set_int_or_uint_prop(&encoder, "keyframe-max-dist", u64::from(key_int_max));
        set_int_or_uint_prop(&encoder, "intra-period-length", u64::from(key_int_max));
        if enc_info.factory_name == "svtav1enc" && encoder.has_property("intra-refresh-type") {
            encoder.set_property_from_str("intra-refresh-type", "IDR");
        }
        if enc_info.factory_name == "vp9enc" {
            if encoder.has_property("deadline") {
                encoder.set_property("deadline", 1i64);
            }
            if encoder.has_property("lag-in-frames") {
                encoder.set_property("lag-in-frames", 0i32);
            }
        }
        if enc_info.factory_name == "av1enc" && encoder.has_property("lag-in-frames") {
            encoder.set_property("lag-in-frames", 0u32);
        }
        if enc_info.factory_name == "x264enc" && encoder.has_property("tune") {
            encoder.set_property_from_str("tune", "zerolatency");
        }
        if enc_info.factory_name == "x265enc" && encoder.has_property("tune") {
            encoder.set_property_from_str("tune", "zerolatency");
        }

        // Apply combined rate control, bitrate, QP, and speed preset.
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
            VideoCodec::Av1 => {
                let parser = gst::ElementFactory::make("av1parse")
                    .build()
                    .context("failed to create av1parse")?;
                let caps = gst::Caps::builder("video/x-av1")
                    .field("stream-format", "obu-stream")
                    .field("alignment", "tu")
                    .build();
                (parser, caps)
            }
            VideoCodec::H264 => {
                let parser = gst::ElementFactory::make("h264parse")
                    .property("config-interval", -1i32)
                    .build()
                    .context("failed to create h264parse")?;
                let caps = gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build();
                (parser, caps)
            }
            VideoCodec::H265 => {
                let parser = gst::ElementFactory::make("h265parse")
                    .property("config-interval", -1i32)
                    .build()
                    .context("failed to create h265parse")?;
                let caps = gst::Caps::builder("video/x-h265")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build();
                (parser, caps)
            }
            VideoCodec::Vp9 => {
                let parser = gst::ElementFactory::make("vp9parse")
                    .build()
                    .context("failed to create vp9parse")?;
                let caps = gst::Caps::builder("video/x-vp9").build();
                (parser, caps)
            }
        };

        let out_capsfilter = gst::ElementFactory::make("capsfilter")
            .property("caps", out_caps)
            .build()
            .context("failed to create output capsfilter")?;

        let appsink = AppSink::builder()
            .name("video_sink")
            .sync(false)
            .max_buffers(2)
            .drop(true)
            .build();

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

        pipeline
            .add_many(&elems)
            .context("failed to add video pipeline elements")?;
        gst::Element::link_many(&elems).context("failed to link video pipeline elements")?;

        let codec = params.codec;
        let codec_generation = params.codec_generation;
        let codec_generation_shared = Arc::new(AtomicU64::new(codec_generation));
        let gen_for_cb = Arc::clone(&codec_generation_shared);
        let cached_av1_seq: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let cached_codec_str: Arc<Mutex<String>> =
            Arc::new(Mutex::new(codec.default_codec_string().to_string()));
        let forwarder = Arc::new(VideoFrameForwarder::new(tx, pli_notify));
        let seq_for_cb = Arc::clone(&cached_av1_seq);
        let cstr_for_cb = Arc::clone(&cached_codec_str);

        appsink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let raw = map.as_slice();
                    let is_keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let pts_us = buffer.pts().map(|p| p.useconds()).unwrap_or(0);

                    let (width, height) = sample
                        .caps()
                        .and_then(|c| c.structure(0))
                        .map(|s| {
                            let w = s
                                .get::<i32>("width")
                                .ok()
                                .and_then(|v| u32::try_from(v).ok());
                            let h = s
                                .get::<i32>("height")
                                .ok()
                                .and_then(|v| u32::try_from(v).ok());
                            (w.unwrap_or(fallback_w), h.unwrap_or(fallback_h))
                        })
                        .unwrap_or((fallback_w, fallback_h));

                    let data = match codec {
                        VideoCodec::Av1 => {
                            if let Some(seq) = extract_av1_sequence_header(raw) {
                                if let Some(cs) = av1_codec_string_from_obu(raw) {
                                    *cstr_for_cb.lock().unwrap() = cs;
                                }
                                *seq_for_cb.lock().unwrap() = Some(seq);
                                Bytes::copy_from_slice(raw)
                            } else if is_keyframe {
                                let seq_guard = seq_for_cb.lock().unwrap();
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
                                *cstr_for_cb.lock().unwrap() = cs;
                            }
                            Bytes::copy_from_slice(raw)
                        }
                        VideoCodec::H265 => {
                            if is_keyframe && let Some(cs) = h265_codec_string_from_annexb(raw) {
                                *cstr_for_cb.lock().unwrap() = cs;
                            }
                            Bytes::copy_from_slice(raw)
                        }
                        VideoCodec::Vp9 => Bytes::copy_from_slice(raw),
                    };

                    let codec_string = cstr_for_cb.lock().unwrap().clone();
                    let frame = EncodedVideoFrame {
                        codec,
                        codec_generation: gen_for_cb.load(Ordering::Acquire),
                        is_keyframe,
                        pts_us,
                        width,
                        height,
                        codec_string,
                        data,
                    };
                    if forwarder.forward(frame) {
                        Ok(gst::FlowSuccess::Ok)
                    } else {
                        Err(gst::FlowError::Eos)
                    }
                })
                .build(),
        );

        // Commit OwnedFd ownership to pipewiresrc only after the entire pipeline is linked.
        if let Some(fd) = pw_fd {
            src.set_property("fd", fd.into_raw_fd());
        }

        start_pipeline(&pipeline, "video")?;
        let bus_task = spawn_bus_watcher(
            &pipeline,
            BusSource::Video(Arc::clone(&codec_generation_shared)),
            event_tx,
        );
        info!(
            "Started {:?} video pipeline via {} gen={} ({}x{} cap, rc={}, {} kbps, {} fps, gop={})",
            params.codec,
            enc_info.factory_name,
            codec_generation,
            fallback_w,
            fallback_h,
            effective_rc.display_name(),
            bitrate_kbps,
            params.fps,
            key_int_max
        );

        Ok(Self {
            codec: params.codec,
            codec_generation,
            codec_generation_shared,
            fps: params.fps,
            encoder_info: enc_info,
            rate_control: effective_rc,
            bitrate_kbps,
            qp: effective_qp,
            pipeline,
            encoder,
            appsink,
            bus_task,
            stopped: false,
        })
    }

    pub fn set_codec_generation(&mut self, generation: u64) {
        self.codec_generation = generation;
        self.codec_generation_shared
            .store(generation, Ordering::Release);
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> LiveUpdate {
        let clamped = kbps.clamp(100, 2_048_000);
        self.bitrate_kbps = clamped;
        if !self.rate_control.uses_bitrate() {
            return LiveUpdate::Deferred;
        }
        if !self.encoder_info.bitrate_is_live() {
            return LiveUpdate::NeedsRebuild;
        }
        apply_bitrate_for_mode(
            &self.encoder,
            &self.encoder_info,
            self.rate_control,
            clamped,
        );
        debug!(
            "Updated {} bitrate to {clamped} kbps",
            self.encoder_info.factory_name
        );
        LiveUpdate::Applied
    }

    pub fn set_rate_control(&mut self, mode: RateControlMode, qp: u32) -> LiveUpdate {
        if !can_apply_rate_control_live(&self.encoder_info, mode) {
            return LiveUpdate::NeedsRebuild;
        }
        let next_qp = if mode.uses_qp() {
            let clamped = self
                .encoder_info
                .qp_spec
                .as_ref()
                .map_or(qp, |s| qp.clamp(s.min, s.max));
            self.qp = clamped;
            clamped
        } else {
            self.qp
        };
        apply_rate_state(
            &self.encoder,
            &self.encoder_info,
            mode,
            self.bitrate_kbps,
            next_qp,
        );
        self.rate_control = mode;
        debug!(
            "Updated {} rate-control to {}",
            self.encoder_info.factory_name,
            mode.display_name()
        );
        LiveUpdate::Applied
    }

    pub fn set_qp(&mut self, qp: u32) -> LiveUpdate {
        self.qp = qp;
        if !self.rate_control.uses_qp() {
            return LiveUpdate::Deferred;
        }
        let Some(ref spec) = self.encoder_info.qp_spec else {
            return LiveUpdate::Deferred;
        };
        if !spec.live {
            return LiveUpdate::NeedsRebuild;
        }
        apply_encoder_qp(&self.encoder, &self.encoder_info, self.rate_control, qp);
        debug!("Updated {} QP to {qp}", self.encoder_info.factory_name);
        LiveUpdate::Applied
    }

    pub fn set_speed_preset(&self, val: u32) -> LiveUpdate {
        let Some(ref spec) = self.encoder_info.speed_spec else {
            return LiveUpdate::Deferred;
        };
        if !spec.live {
            return LiveUpdate::NeedsRebuild;
        }
        apply_encoder_speed(&self.encoder, &self.encoder_info, val);
        debug!(
            "Updated {} {} to {val}",
            self.encoder_info.factory_name, spec.property
        );
        LiveUpdate::Applied
    }

    pub fn force_keyframe(&self) {
        if let Some(pad) = self.appsink.static_pad("sink") {
            let ev = UpstreamForceKeyUnitEvent::builder()
                .all_headers(true)
                .build();
            if !pad.push_event(ev) {
                warn!("force_keyframe event was not accepted by pipeline");
            }
        }
    }

    pub fn default_config(&self, width: u32, height: u32) -> VideoConfig {
        VideoConfig {
            codec: self.codec,
            width,
            height,
            fps: self.fps,
            codec_string: self.codec.default_codec_string().into(),
        }
    }

    pub async fn stop(mut self) {
        self.stopped = true;
        if let Some(task) = self.bus_task.take() {
            task.abort();
        }
        let pipe = self.pipeline.clone();
        let _ = tokio::time::timeout(
            PIPELINE_STOP_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _ = pipe.set_state(gst::State::Null);
            }),
        )
        .await;
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Some(task) = self.bus_task.take() {
            task.abort();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

pub struct AudioPipeline {
    pipeline: gst::Pipeline,
    opus_enc: gst::Element,
    bus_task: Option<tokio::task::JoinHandle<()>>,
    stopped: bool,
}

pub fn make_pipewire_audio_src_for_target(
    capture_node_name: &str,
    target: Option<&AudioTargetSpec>,
) -> Result<gst::Element> {
    gst::init().context("failed to initialize GStreamer")?;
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
        .context("failed to create audio pipewiresrc")
}

pub fn make_pipewire_audio_src(
    capture_node_name: &str,
    selection: &AudioSelection,
) -> Result<gst::Element> {
    match selection {
        AudioSelection::DefaultSinkMonitor => {
            make_pipewire_audio_src_for_target(capture_node_name, None)
        }
        AudioSelection::Targets(targets) if targets.len() == 1 => {
            make_pipewire_audio_src_for_target(capture_node_name, Some(&targets[0]))
        }
        AudioSelection::Targets(targets) if targets.is_empty() => {
            Err(anyhow!("cannot create audio pipeline with empty targets"))
        }
        AudioSelection::Targets(_) => Err(anyhow!(
            "multiple audio targets require the audiomixer pipeline"
        )),
        AudioSelection::Disabled => Err(anyhow!("cannot create audio pipeline when disabled")),
    }
}

pub fn make_opus_enc(bitrate_bps: u32, frame_ms: OpusFrameMs) -> Result<gst::Element> {
    gst::init().context("failed to initialize GStreamer")?;
    let clamped_br = bitrate_bps.clamp(MIN_AUDIO_BITRATE_BPS, MAX_AUDIO_BITRATE_BPS) as i32;
    gst::ElementFactory::make("opusenc")
        .property("bitrate", clamped_br)
        .property_from_str("frame-size", frame_ms.gst_nick())
        .property("inband-fec", true)
        .property("packet-loss-percentage", 5i32)
        .property_from_str("audio-type", "generic")
        .property("perfect-timestamp", true)
        .property("tolerance", 200_000_000i64)
        .build()
        .context("failed to create opusenc")
}

pub fn make_audio_mixer(frame_ms: OpusFrameMs) -> Result<gst::Element> {
    gst::init().context("failed to initialize GStreamer")?;
    gst::ElementFactory::make("audiomixer")
        .property("force-live", true)
        .property("latency", 40_000_000u64)
        .property("ignore-inactive-pads", true)
        .property(
            "output-buffer-duration",
            u64::from(frame_ms.as_u16()) * 1_000_000u64,
        )
        .build()
        .context("failed to create audiomixer")
}

impl AudioPipeline {
    pub fn from_pipewire(
        capture_node_name: &str,
        selection: &AudioSelection,
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
        generation: u64,
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self> {
        match selection {
            AudioSelection::DefaultSinkMonitor => {
                let src = make_pipewire_audio_src_for_target(capture_node_name, None)?;
                Self::build_with_sources(vec![src], bitrate_bps, frame_ms, generation, tx, event_tx)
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
                Self::build_with_sources(srcs, bitrate_bps, frame_ms, generation, tx, event_tx)
            }
            AudioSelection::Targets(_) | AudioSelection::Disabled => {
                Err(anyhow!("cannot create audio pipeline when disabled"))
            }
        }
    }

    pub fn synthetic(
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self> {
        Self::synthetic_with_generation(bitrate_bps, frame_ms, 1, tx, event_tx)
    }

    pub fn synthetic_with_generation(
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
        generation: u64,
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self> {
        gst::init().context("failed to initialize GStreamer")?;
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("samplesperbuffer", 960i32)
            .build()
            .context("failed to create audiotestsrc")?;
        Self::build_with_sources(vec![src], bitrate_bps, frame_ms, generation, tx, event_tx)
    }

    fn build_with_sources(
        srcs: Vec<gst::Element>,
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
        generation: u64,
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self> {
        if srcs.is_empty() {
            return Err(anyhow!("audio pipeline requires at least one source"));
        }
        let pipeline = gst::Pipeline::new();
        let src_count = srcs.len();
        let audio_caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build();
        let opusenc = make_opus_enc(bitrate_bps, frame_ms)?;
        let clamped_br = opusenc.property::<i32>("bitrate");
        let appsink = AppSink::builder()
            .name("audio_sink")
            .sync(false)
            .max_buffers(16)
            .drop(true)
            .build();

        if src_count == 1 {
            let src = srcs.into_iter().next().unwrap();
            let queue = gst::ElementFactory::make("queue")
                .property("max-size-buffers", 0u32)
                .property("max-size-bytes", 0u32)
                .property("max-size-time", 200_000_000u64)
                .property_from_str("leaky", "downstream")
                .build()
                .context("failed to create audio queue")?;
            let convert = gst::ElementFactory::make("audioconvert")
                .build()
                .context("failed to create audioconvert")?;
            let resample = gst::ElementFactory::make("audioresample")
                .build()
                .context("failed to create audioresample")?;
            let capsfilter = gst::ElementFactory::make("capsfilter")
                .property("caps", audio_caps)
                .build()
                .context("failed to create audio capsfilter")?;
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
                .context("failed to add audio pipeline elements")?;
            gst::Element::link_many([
                &src,
                &queue,
                &convert,
                &resample,
                &capsfilter,
                &opusenc,
                appsink.upcast_ref(),
            ])
            .context("failed to link audio pipeline elements")?;
        } else {
            let mixer = make_audio_mixer(frame_ms)?;
            let out_convert = gst::ElementFactory::make("audioconvert")
                .build()
                .context("failed to create mixer audioconvert")?;
            let out_caps = gst::ElementFactory::make("capsfilter")
                .property("caps", audio_caps.clone())
                .build()
                .context("failed to create mixer audio capsfilter")?;

            pipeline
                .add_many([
                    &mixer,
                    &out_convert,
                    &out_caps,
                    &opusenc,
                    appsink.upcast_ref(),
                ])
                .context("failed to add mixer audio elements")?;
            gst::Element::link_many([
                &mixer,
                &out_convert,
                &out_caps,
                &opusenc,
                appsink.upcast_ref(),
            ])
            .context("failed to link mixer audio output chain")?;

            for (idx, src) in srcs.into_iter().enumerate() {
                let queue = gst::ElementFactory::make("queue")
                    .name(format!("audio_q_{idx}"))
                    .property("max-size-buffers", 0u32)
                    .property("max-size-bytes", 0u32)
                    .property("max-size-time", 200_000_000u64)
                    .property_from_str("leaky", "downstream")
                    .build()
                    .context("failed to create audio branch queue")?;
                let convert = gst::ElementFactory::make("audioconvert")
                    .name(format!("audio_conv_{idx}"))
                    .build()
                    .context("failed to create audio branch audioconvert")?;
                let resample = gst::ElementFactory::make("audioresample")
                    .name(format!("audio_resamp_{idx}"))
                    .build()
                    .context("failed to create audio branch audioresample")?;
                let capsfilter = gst::ElementFactory::make("capsfilter")
                    .name(format!("audio_caps_{idx}"))
                    .property("caps", audio_caps.clone())
                    .build()
                    .context("failed to create audio branch capsfilter")?;

                pipeline
                    .add_many([&src, &queue, &convert, &resample, &capsfilter])
                    .context("failed to add audio branch elements")?;
                gst::Element::link_many([&src, &queue, &convert, &resample, &capsfilter])
                    .context("failed to link audio branch elements")?;
                capsfilter
                    .link(&mixer)
                    .context("failed to link audio branch to audiomixer")?;
            }
        }

        appsink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let pts_us = buffer.pts().map(|p| p.useconds()).unwrap_or(0);
                    match tx.try_send(EncodedAudioFrame {
                        pts_us,
                        data: Bytes::copy_from_slice(map.as_slice()),
                    }) {
                        Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {
                            Ok(gst::FlowSuccess::Ok)
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => Err(gst::FlowError::Eos),
                    }
                })
                .build(),
        );

        start_pipeline(&pipeline, "audio")?;
        let bus_task = spawn_bus_watcher(&pipeline, BusSource::Audio(generation), event_tx);
        info!(
            "Started Opus audio pipeline ({src_count} source(s), {clamped_br} bps, {}ms frames)",
            frame_ms.as_u16()
        );
        Ok(Self {
            pipeline,
            opus_enc: opusenc,
            bus_task,
            stopped: false,
        })
    }

    pub fn set_bitrate(&self, bitrate_bps: u32) {
        let clamped = bitrate_bps.clamp(MIN_AUDIO_BITRATE_BPS, MAX_AUDIO_BITRATE_BPS) as i32;
        self.opus_enc.set_property("bitrate", clamped);
        debug!("Updated Opus bitrate to {clamped} bps");
    }

    pub async fn stop(mut self) {
        self.stopped = true;
        if let Some(task) = self.bus_task.take() {
            task.abort();
        }
        let pipe = self.pipeline.clone();
        let _ = tokio::time::timeout(
            PIPELINE_STOP_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let _ = pipe.set_state(gst::State::Null);
            }),
        )
        .await;
    }
}

impl Drop for AudioPipeline {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Some(task) = self.bus_task.take() {
            task.abort();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    // CI runs `cargo test -p qs-sender -- --skip hardware_ --skip opusenc_` with only
    // plugins-base and pipewire installed. Prefix plugin/GPU-requiring tests with `hardware_`
    // or guard them with an early return when the plugin is absent.
    use super::*;

    #[test]
    fn svtav1_rate_props_preserve_vbr_headroom_and_clamp_cap() {
        let cbr = compute_svtav1_rate_props(RateControlMode::Cbr, 8_000, 35);
        assert_eq!(cbr.target_bitrate, 8_000);
        assert_eq!(cbr.max_bitrate, 0);
        assert_eq!(cbr.crf, -1);

        let vbr = compute_svtav1_rate_props(RateControlMode::Vbr, 8_000, 35);
        assert_eq!(vbr.target_bitrate, 8_000);
        assert_eq!(vbr.max_bitrate, 0);
        assert_eq!(vbr.crf, -1);

        let vbr_cap = compute_svtav1_rate_props(RateControlMode::Vbr, 150_000, 35);
        assert_eq!(vbr_cap.target_bitrate, 100_000);
        assert_eq!(vbr_cap.max_bitrate, 0);

        let cqp = compute_svtav1_rate_props(RateControlMode::Cqp, 8_000, 28);
        assert_eq!(cqp.target_bitrate, 0);
        assert_eq!(cqp.max_bitrate, 0);
        assert_eq!(cqp.crf, 28);

        let qvbr = compute_svtav1_rate_props(RateControlMode::Qvbr, 8_000, 28);
        assert_eq!(qvbr.target_bitrate, 0);
        assert_eq!(qvbr.max_bitrate, 8_000);
        assert_eq!(qvbr.crf, 28);

        let qvbr_cap = compute_svtav1_rate_props(RateControlMode::Qvbr, 150_000, 28);
        assert_eq!(qvbr_cap.target_bitrate, 0);
        assert_eq!(qvbr_cap.max_bitrate, 100_000);
        assert_eq!(qvbr_cap.crf, 28);
    }

    #[test]
    fn fits_even_dimensions_and_clamps_gop() {
        assert_eq!(
            fit_even_dimensions(Some(2560), Some(1440), 1920, 1080),
            Some((1920, 1080))
        );
        assert_eq!(
            fit_even_dimensions(Some(1280), Some(720), 1920, 1080),
            Some((1280, 720))
        );
        assert_eq!(
            fit_even_dimensions(Some(3440), Some(1440), 1920, 1080),
            Some((1920, 804))
        );
        assert_eq!(fit_even_dimensions(None, None, 1920, 1080), None);
        assert_eq!(compute_key_int_max(60), 300);
        assert_eq!(compute_key_int_max(240), 1024);
        assert_eq!(compute_key_int_max(1), 30);
    }

    #[test]
    fn pipewiresrc_keepalive_and_fd_property_types_match() {
        let src = make_pipewire_video_src(42, 1000).expect("pipewiresrc should construct cleanly");
        assert_eq!(src.property::<i32>("keepalive-time"), 1000);
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd: OwnedFd = a.into();
        src.set_property("fd", fd.into_raw_fd());
        drop(src);
    }

    #[test]
    fn pipewiresrc_audio_target_sets_expected_properties() {
        let def =
            make_pipewire_audio_src("qs-test-def", &AudioSelection::DefaultSinkMonitor).unwrap();
        assert!(def.property::<bool>("autoconnect"));
        assert_eq!(def.property::<i32>("min-buffers"), 8);
        assert!(def.property::<Option<String>>("target-object").is_none());
        let def_props = def.property::<gst::Structure>("stream-properties");
        assert!(def_props.get::<bool>("stream.capture.sink").unwrap());
        assert_eq!(def_props.get::<String>("media.type").unwrap(), "Audio");
        assert_eq!(
            def_props.get::<String>("media.category").unwrap(),
            "Capture"
        );
        assert_eq!(def_props.get::<String>("media.role").unwrap(), "Music");
        assert_eq!(
            def_props.get::<String>("node.latency").unwrap(),
            "512/48000"
        );
        assert!(def_props.get::<bool>("node.dont-fallback").is_err());

        let sink = make_pipewire_audio_src(
            "qs-test-sink",
            &AudioSelection::Targets(vec![AudioTargetSpec {
                target_object: "easyeffects_sink".into(),
                capture_sink: true,
                label: "[Sink monitor] Easy Effects Sink".into(),
            }]),
        )
        .unwrap();
        assert!(sink.property::<bool>("autoconnect"));
        assert_eq!(
            sink.property::<Option<String>>("target-object").as_deref(),
            Some("easyeffects_sink")
        );
        let sink_props = sink.property::<gst::Structure>("stream-properties");
        assert!(sink_props.get::<bool>("stream.capture.sink").unwrap());
        assert!(sink_props.get::<bool>("node.dont-fallback").unwrap());

        let app = make_pipewire_audio_src(
            "qs-test-app",
            &AudioSelection::Targets(vec![AudioTargetSpec {
                target_object: "913".into(),
                capture_sink: false,
                label: "[App] PengVIn".into(),
            }]),
        )
        .unwrap();
        assert!(app.property::<bool>("autoconnect"));
        assert_eq!(
            app.property::<Option<String>>("target-object").as_deref(),
            Some("913")
        );
        let app_props = app.property::<gst::Structure>("stream-properties");
        assert!(app_props.get::<bool>("stream.capture.sink").is_err());
        assert!(app_props.get::<bool>("node.dont-fallback").unwrap());

        assert!(make_pipewire_audio_src("qs-test-off", &AudioSelection::Disabled).is_err());
        assert!(
            make_pipewire_audio_src("qs-test-empty", &AudioSelection::Targets(vec![])).is_err()
        );
        assert!(
            make_pipewire_audio_src(
                "qs-test-multi",
                &AudioSelection::Targets(vec![
                    AudioTargetSpec {
                        target_object: "easyeffects_sink".into(),
                        capture_sink: true,
                        label: "a".into(),
                    },
                    AudioTargetSpec {
                        target_object: "913".into(),
                        capture_sink: false,
                        label: "b".into(),
                    },
                ]),
            )
            .is_err()
        );
    }

    #[test]
    fn audio_encoder_and_mixer_set_expected_properties() {
        let enc = make_opus_enc(128_000, OpusFrameMs::Ms20).unwrap();
        assert!(enc.property::<bool>("perfect-timestamp"));
        assert_eq!(enc.property::<i64>("tolerance"), 200_000_000);
        assert_eq!(enc.property::<i32>("bitrate"), 128_000);
        assert_eq!(
            make_opus_enc(0, OpusFrameMs::Ms20)
                .unwrap()
                .property::<i32>("bitrate"),
            MIN_AUDIO_BITRATE_BPS as i32
        );
        assert_eq!(
            make_opus_enc(1_000_000, OpusFrameMs::Ms20)
                .unwrap()
                .property::<i32>("bitrate"),
            MAX_AUDIO_BITRATE_BPS as i32
        );

        let mixer = make_audio_mixer(OpusFrameMs::Ms20).unwrap();
        assert!(mixer.property::<bool>("force-live"));
        assert!(mixer.property::<bool>("ignore-inactive-pads"));
        assert_eq!(mixer.property::<u64>("latency"), 40_000_000);
        assert_eq!(mixer.property::<u64>("output-buffer-duration"), 20_000_000);
    }

    #[test]
    fn build_raw_video_caps_includes_va_and_system_fallback() {
        gst::init().unwrap();
        let live_no_size = build_raw_video_caps(None, (1920, 1080), 60, true, false);
        assert_eq!(live_no_size.size(), 2);
        assert!(
            live_no_size
                .features(0)
                .unwrap()
                .contains("memory:VAMemory")
        );
        assert!(
            !live_no_size
                .features(1)
                .unwrap()
                .contains("memory:VAMemory")
        );

        let synth = build_raw_video_caps(Some((640, 360)), (640, 360), 30, true, true);
        assert_eq!(synth.size(), 1);
        assert!(!synth.features(0).unwrap().contains("memory:VAMemory"));

        // max_dims == 128 or < 128 must emit scalar 128 (never invalid IntRange [128, 128]).
        let min_scalar = build_raw_video_caps(None, (128, 100), 60, false, false);
        let st = min_scalar.structure(0).unwrap();
        assert_eq!(st.get::<i32>("width").unwrap(), 128);
        assert_eq!(st.get::<i32>("height").unwrap(), 128);
    }

    #[tokio::test]
    async fn video_frame_forwarder_gates_deltas_on_full_and_stops_on_close() {
        let (tx, mut rx) = mpsc::channel(1);
        let notify = Arc::new(Notify::new());
        let fwd = VideoFrameForwarder::new(tx, Arc::clone(&notify));
        let mk = |is_key| EncodedVideoFrame {
            codec: VideoCodec::Av1,
            codec_generation: 1,
            is_keyframe: is_key,
            pts_us: 0,
            width: 640,
            height: 360,
            codec_string: "av01.0.08M.08".into(),
            data: Bytes::from_static(&[1, 2]),
        };
        assert!(fwd.forward(mk(true)));
        // Channel full -> drops delta and sets needs_keyframe gate.
        assert!(fwd.forward(mk(false)));
        let _ = rx.recv().await.unwrap();
        // Subsequent delta must be skipped until keyframe arrives.
        assert!(fwd.forward(mk(false)));
        assert!(rx.try_recv().is_err());
        // Keyframe clears gate.
        assert!(fwd.forward(mk(true)));
        assert!(rx.recv().await.unwrap().is_keyframe);
        // Closed channel returns false.
        drop(rx);
        assert!(!fwd.forward(mk(true)));
    }

    #[tokio::test]
    async fn hardware_vaav1enc_encodes_and_responds_to_bitrate_and_pli() {
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let mut pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::Av1,
                codec_generation: 1,
                src_width: Some(640),
                src_height: Some(360),
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate_kbps: 2000,
                encoder_factory: Some("vaav1enc".into()),
                rate_control: RateControlMode::Cbr,
                qp: None,
                speed_preset: None,
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        )
        .expect("vaav1enc synthetic pipeline should start");

        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for AV1 frame")
            .expect("AV1 channel closed");
        assert!(first.is_keyframe);
        assert!(first.codec_string.starts_with("av01."));

        let mut saw_delta = false;
        for _ in 0..10 {
            let f = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if !f.is_keyframe {
                saw_delta = true;
                break;
            }
        }
        assert!(saw_delta);

        assert_eq!(pipe.set_bitrate(1500), LiveUpdate::Applied);
        pipe.force_keyframe();

        let mut saw_forced = false;
        for _ in 0..15 {
            if let Ok(Some(f)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
                && f.is_keyframe
            {
                saw_forced = true;
                break;
            }
        }
        pipe.stop().await;
        assert!(saw_forced);
    }

    #[tokio::test]
    async fn hardware_vah264enc_encodes_annexb_with_sps() {
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let mut pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::H264,
                codec_generation: 2,
                src_width: Some(640),
                src_height: Some(360),
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate_kbps: 2000,
                encoder_factory: Some("vah264enc".into()),
                rate_control: RateControlMode::Cbr,
                qp: None,
                speed_preset: None,
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        )
        .expect("vah264enc synthetic pipeline should start");

        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.is_keyframe);
        assert!(first.codec_string.starts_with("avc1."));
        assert!(h264_codec_string_from_annexb(&first.data).is_some());

        let mut saw_delta = false;
        for _ in 0..10 {
            let f = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if !f.is_keyframe {
                saw_delta = true;
                break;
            }
        }
        assert!(saw_delta);

        assert_eq!(pipe.set_bitrate(1200), LiveUpdate::Applied);
        pipe.force_keyframe();

        let mut saw_forced = false;
        for _ in 0..15 {
            if let Ok(Some(f)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
                && f.is_keyframe
            {
                saw_forced = true;
                break;
            }
        }
        pipe.stop().await;
        assert!(saw_forced);
    }

    #[test]
    fn hardware_encoder_discovery_finds_local_va_and_software_encoders() {
        let reg = EncoderRegistry::discover().expect("discover encoders");
        let supported = reg.supported_codecs();
        assert!(supported.contains(&VideoCodec::Av1));
        assert!(supported.contains(&VideoCodec::H264));
        assert!(!reg.encoders_for(VideoCodec::Av1).is_empty());
        assert!(!reg.encoders_for(VideoCodec::H264).is_empty());
    }

    #[tokio::test]
    async fn hardware_va_h264_h265_expose_live_qp_spec_and_cqp_transitions() {
        let reg = EncoderRegistry::discover().unwrap();
        for (codec, factory) in [
            (VideoCodec::H264, "vah264enc"),
            (VideoCodec::H265, "vah265enc"),
        ] {
            let Some(enc) = reg.resolve(codec, Some(factory)) else {
                continue;
            };
            assert!(enc.qp_spec.is_some(), "{factory} should expose qpi/qpp/qpb");
            assert!(
                enc.qp_spec.as_ref().unwrap().live,
                "{factory} QP should be live"
            );

            let (tx, _rx) = mpsc::channel(8);
            let (ev_tx, _ev_rx) = mpsc::channel(8);
            let mut pipe = VideoPipeline::synthetic(
                VideoParams {
                    codec,
                    codec_generation: 1,
                    src_width: Some(640),
                    src_height: Some(360),
                    max_width: 640,
                    max_height: 360,
                    fps: 30,
                    bitrate_kbps: 2_500,
                    encoder_factory: Some(factory.into()),
                    rate_control: RateControlMode::Cqp,
                    qp: Some(24),
                    speed_preset: None,
                },
                tx,
                ev_tx,
                Arc::new(Notify::new()),
            )
            .unwrap();
            // Bitrate update in CQP is Deferred and updates stored bitrate_kbps without touching encoder.
            assert_eq!(pipe.set_bitrate(3_200), LiveUpdate::Deferred);
            assert_eq!(pipe.bitrate_kbps, 3_200);
            assert_eq!(pipe.set_qp(28), LiveUpdate::Applied);
            assert_eq!(pipe.encoder.property::<u32>("qpi"), 28);
            assert_eq!(pipe.encoder.property::<u32>("qpp"), 28);
            // Switching live CQP -> CBR applies stored bitrate_kbps.
            assert_eq!(
                pipe.set_rate_control(RateControlMode::Cbr, 28),
                LiveUpdate::Applied
            );
            assert_eq!(pipe.encoder.property::<u32>("bitrate"), 3_200);
            pipe.stop().await;
        }
    }

    #[tokio::test]
    async fn hardware_vah265enc_encodes_annexb_with_sps() {
        let reg = EncoderRegistry::discover().unwrap();
        if reg.resolve(VideoCodec::H265, Some("vah265enc")).is_none() {
            return;
        }
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let mut pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::H265,
                codec_generation: 3,
                src_width: Some(640),
                src_height: Some(360),
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate_kbps: 2000,
                encoder_factory: Some("vah265enc".into()),
                rate_control: RateControlMode::Cbr,
                qp: None,
                speed_preset: None,
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        )
        .expect("vah265enc synthetic pipeline should start");

        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for H.265 frame")
            .expect("H.265 channel closed");
        assert!(first.is_keyframe);
        assert!(
            first.codec_string.starts_with("hev1."),
            "unexpected H.265 codec string: {}",
            first.codec_string
        );
        assert!(h265_codec_string_from_annexb(&first.data).is_some());
        assert_eq!(pipe.set_bitrate(1500), LiveUpdate::Applied);
        pipe.stop().await;
    }

    #[tokio::test]
    async fn software_vp9enc_encodes_frames() {
        let reg = EncoderRegistry::discover().unwrap();
        if reg.resolve(VideoCodec::Vp9, Some("vp9enc")).is_none() {
            return;
        }
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::Vp9,
                codec_generation: 4,
                src_width: Some(320),
                src_height: Some(240),
                max_width: 320,
                max_height: 240,
                fps: 30,
                bitrate_kbps: 1000,
                encoder_factory: Some("vp9enc".into()),
                rate_control: RateControlMode::Cbr,
                qp: None,
                speed_preset: Some(8),
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        )
        .expect("vp9enc synthetic pipeline should start");

        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for VP9 frame")
            .expect("VP9 channel closed");
        assert!(!first.data.is_empty());
        assert!(first.codec_string.starts_with("vp09."));
        pipe.stop().await;
    }

    #[tokio::test]
    async fn vulkan_h264_encodes_if_available() {
        let reg = EncoderRegistry::discover().unwrap();
        let Some(vk) = reg
            .encoders_for(VideoCodec::H264)
            .iter()
            .find(|e| e.kind == EncoderBackendKind::Vulkan)
        else {
            return;
        };
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let Ok(pipe) = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::H264,
                codec_generation: 5,
                src_width: Some(640),
                src_height: Some(360),
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate_kbps: 2000,
                encoder_factory: Some(vk.factory_name.clone()),
                rate_control: RateControlMode::Cbr,
                qp: None,
                speed_preset: None,
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        ) else {
            // Vulkan runtime may be unavailable inside headless/sandboxed environments.
            return;
        };

        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for Vulkan H.264 frame")
            .expect("Vulkan H.264 channel closed");
        assert!(!first.data.is_empty());
        pipe.stop().await;
    }

    #[tokio::test]
    async fn opusenc_produces_20ms_frames_and_drop_stops_pipeline() {
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let pipe = AudioPipeline::synthetic(128_000, OpusFrameMs::Ms20, tx, ev_tx)
            .expect("opusenc synthetic pipeline should start");
        let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!frame.data.is_empty());
        pipe.set_bitrate(192_000);
        assert_eq!(pipe.opus_enc.property::<i32>("bitrate"), 192_000);
        // Drop without calling .stop() to verify RAII teardown.
        drop(pipe);
    }

    #[tokio::test]
    async fn audiomixer_combines_multiple_synthetic_sources_into_opus() {
        gst::init().unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let src1 = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("freq", 440.0f64)
            .property("samplesperbuffer", 960i32)
            .build()
            .unwrap();
        let src2 = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("freq", 660.0f64)
            .property("samplesperbuffer", 960i32)
            .build()
            .unwrap();
        let pipe = AudioPipeline::build_with_sources(
            vec![src1, src2],
            128_000,
            OpusFrameMs::Ms20,
            1,
            tx,
            ev_tx,
        )
        .expect("audiomixer synthetic pipeline should start");
        let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!frame.data.is_empty());
        pipe.stop().await;
    }

    #[test]
    fn compute_bitrate_speed_enum_and_live_rc_matrix() {
        let bps_signed = BitrateSpec {
            property: "target-bitrate",
            unit: BitrateUnit::Bps,
            signed: true,
            min: 0,
            max: i32::MAX as u32,
            live: true,
        };
        assert_eq!(compute_bitrate_value(&bps_signed, 6_000), 6_000_000);
        assert_eq!(
            compute_bitrate_value(&bps_signed, 3_000_000),
            i32::MAX as u64
        );
        let kbps_capped = BitrateSpec {
            property: "bitrate",
            unit: BitrateUnit::Kbps,
            signed: false,
            min: 100,
            max: 102_400,
            live: false,
        };
        assert_eq!(compute_bitrate_value(&kbps_capped, 50), 100);
        assert_eq!(compute_bitrate_value(&kbps_capped, 200_000), 102_400);

        let enum_spec = SpeedPresetSpec {
            property: "speed-preset",
            kind: SpeedPresetKind::Enum(vec![
                (0, "no-preset".into()),
                (1, "ultrafast".into()),
                (10, "placebo".into()),
            ]),
            min: 1,
            max: 10,
            default_value: 1,
            live: false,
            lower_is_better_quality: false,
        };
        assert_eq!(resolve_speed_enum_nick(&enum_spec, 0), Some("ultrafast"));
        assert_eq!(resolve_speed_enum_nick(&enum_spec, 10), Some("placebo"));
        assert_eq!(resolve_speed_enum_nick(&enum_spec, 5), None);

        for rc_live in [false, true] {
            for br_live in [false, true] {
                for qp_live in [false, true] {
                    let enc = DiscoveredEncoder {
                        codec: VideoCodec::H264,
                        factory_name: "fakeenc".into(),
                        display_name: "Fake".into(),
                        kind: EncoderBackendKind::Software,
                        priority: 10,
                        rate_control_modes: vec![
                            RateControlMode::Cbr,
                            RateControlMode::Vbr,
                            RateControlMode::Cqp,
                            RateControlMode::Qvbr,
                        ],
                        rc_strategy: RateControlStrategy::Fixed,
                        rate_control_live: rc_live,
                        bitrate_spec: Some(BitrateSpec {
                            property: "bitrate",
                            unit: BitrateUnit::Kbps,
                            signed: false,
                            min: 100,
                            max: 50_000,
                            live: br_live,
                        }),
                        speed_spec: None,
                        qp_spec: Some(crate::encoder::QpSpec {
                            props: QpProps::Single("qp"),
                            min: 0,
                            max: 51,
                            default_value: 26,
                            live: qp_live,
                        }),
                        va_postproc_factory: None,
                        raw_format: "I420",
                    };
                    assert_eq!(
                        can_apply_rate_control_live(&enc, RateControlMode::Cbr),
                        rc_live && br_live
                    );
                    assert_eq!(
                        can_apply_rate_control_live(&enc, RateControlMode::Vbr),
                        rc_live && br_live
                    );
                    assert_eq!(
                        can_apply_rate_control_live(&enc, RateControlMode::Cqp),
                        rc_live && qp_live
                    );
                    assert_eq!(
                        can_apply_rate_control_live(&enc, RateControlMode::Qvbr),
                        rc_live && br_live && qp_live
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn hardware_x265enc_builds_if_installed() {
        let reg = EncoderRegistry::discover().unwrap();
        if reg.resolve(VideoCodec::H265, Some("x265enc")).is_none() {
            return;
        }
        let (tx, mut rx) = mpsc::channel(16);
        let (ev_tx, _ev_rx) = mpsc::channel(8);
        let pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::H265,
                codec_generation: 9,
                src_width: Some(320),
                src_height: Some(240),
                max_width: 320,
                max_height: 240,
                fps: 30,
                bitrate_kbps: 1_000,
                encoder_factory: Some("x265enc".into()),
                rate_control: RateControlMode::Cbr,
                qp: None,
                speed_preset: None,
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        )
        .expect("x265enc synthetic pipeline should build without GType panics");
        let _ = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        pipe.stop().await;
    }

    fn codec_string_prefix(codec: VideoCodec) -> &'static str {
        match codec {
            VideoCodec::Av1 => "av01.",
            VideoCodec::H265 => "hev1.",
            VideoCodec::H264 => "avc1.",
            VideoCodec::Vp9 => "vp09.",
        }
    }

    fn verify_codec_parser(codec: VideoCodec, data: &[u8]) -> bool {
        match codec {
            VideoCodec::Av1 => av1_codec_string_from_obu(data).is_some(),
            VideoCodec::H264 => h264_codec_string_from_annexb(data).is_some(),
            VideoCodec::H265 => h265_codec_string_from_annexb(data).is_some(),
            VideoCodec::Vp9 => !data.is_empty(),
        }
    }

    fn pick_alternate_qp(spec: &crate::encoder::QpSpec, cur: u32) -> Option<u32> {
        if spec.min >= spec.max {
            return None;
        }
        let clamped = cur.clamp(spec.min, spec.max);
        if clamped < spec.max {
            Some(clamped + 1)
        } else {
            Some(clamped - 1)
        }
    }

    fn read_uint_prop(elem: &gst::Element, prop: &str) -> Option<u64> {
        let pspec = elem.find_property(prop)?;
        if pspec.is::<glib::ParamSpecUInt>() {
            Some(u64::from(elem.property::<u32>(prop)))
        } else if pspec.is::<glib::ParamSpecInt>() {
            u64::try_from(elem.property::<i32>(prop)).ok()
        } else if pspec.is::<glib::ParamSpecUInt64>() {
            Some(elem.property::<u64>(prop))
        } else if pspec.is::<glib::ParamSpecInt64>() {
            u64::try_from(elem.property::<i64>(prop)).ok()
        } else {
            None
        }
    }

    fn assert_no_bus_event(ev_rx: &mut mpsc::Receiver<PipelineEvent>, ctx: &str) {
        if let Ok(ev) = ev_rx.try_recv() {
            panic!("unexpected pipeline bus event during {ctx}: {ev:?}");
        }
    }

    async fn recv_video_matching(
        rx: &mut mpsc::Receiver<EncodedVideoFrame>,
        ev_rx: &mut mpsc::Receiver<PipelineEvent>,
        timeout: Duration,
        ctx: &str,
        mut pred: impl FnMut(&EncodedVideoFrame) -> bool,
    ) -> EncodedVideoFrame {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remain.is_zero(),
                "timed out waiting for video frame ({ctx})"
            );
            tokio::select! {
                ev = ev_rx.recv() => {
                    match ev {
                        Some(ev) => panic!("unexpected pipeline bus event while waiting ({ctx}): {ev:?}"),
                        None => panic!("pipeline event channel closed unexpectedly while waiting ({ctx})"),
                    }
                }
                res = tokio::time::timeout(remain, rx.recv()) => {
                    let frame = res
                        .unwrap_or_else(|_| panic!("timed out waiting for video frame ({ctx})"))
                        .unwrap_or_else(|| panic!("video frame channel closed ({ctx})"));
                    if pred(&frame) {
                        return frame;
                    }
                }
            }
        }
    }

    async fn assert_advancing_frames(
        rx: &mut mpsc::Receiver<EncodedVideoFrame>,
        ev_rx: &mut mpsc::Receiver<PipelineEvent>,
        prev_pts_hint: u64,
        min_frames: usize,
        timeout: Duration,
        ctx: &str,
    ) -> u64 {
        let mut max_seen = prev_pts_hint;
        while let Ok(f) = rx.try_recv() {
            max_seen = max_seen.max(f.pts_us);
        }
        assert_no_bus_event(ev_rx, ctx);
        let mut got = 0usize;
        while got < min_frames {
            let f =
                recv_video_matching(rx, ev_rx, timeout, ctx, |frame| frame.pts_us > max_seen).await;
            max_seen = f.pts_us;
            got += 1;
        }
        assert_no_bus_event(ev_rx, ctx);
        max_seen
    }

    struct ExpectedVideoFrame {
        generation: u64,
        width: u32,
        height: u32,
        codec: VideoCodec,
        require_delta: bool,
    }

    async fn verify_video_pipeline_output(
        rx: &mut mpsc::Receiver<EncodedVideoFrame>,
        ev_rx: &mut mpsc::Receiver<PipelineEvent>,
        exp: ExpectedVideoFrame,
        ctx: &str,
    ) -> u64 {
        let kf =
            recv_video_matching(rx, ev_rx, Duration::from_secs(6), ctx, |f| f.is_keyframe).await;
        assert!(!kf.data.is_empty(), "{ctx}: empty keyframe");
        assert_eq!(kf.width, exp.width, "{ctx}: width mismatch");
        assert_eq!(kf.height, exp.height, "{ctx}: height mismatch");
        assert_eq!(
            kf.codec_generation, exp.generation,
            "{ctx}: generation mismatch"
        );
        assert!(
            kf.codec_string.starts_with(codec_string_prefix(exp.codec)),
            "{ctx}: unexpected codec string {} for {:?}",
            kf.codec_string,
            exp.codec
        );
        assert!(
            verify_codec_parser(exp.codec, &kf.data),
            "{ctx}: keyframe bitstream failed parser check for {:?}",
            exp.codec
        );
        let mut last_pts = kf.pts_us;
        if exp.require_delta {
            let d = recv_video_matching(rx, ev_rx, Duration::from_secs(4), ctx, |f| !f.is_keyframe)
                .await;
            assert_eq!(
                d.codec_generation, exp.generation,
                "{ctx}: delta generation mismatch"
            );
            last_pts = last_pts.max(d.pts_us);
        }
        assert_no_bus_event(ev_rx, ctx);
        last_pts
    }

    enum StartOutcome {
        Started {
            pipe: Box<VideoPipeline>,
            rx: mpsc::Receiver<EncodedVideoFrame>,
            ev_rx: mpsc::Receiver<PipelineEvent>,
        },
        SkippedVulkan,
    }

    fn start_synthetic_with_vulkan_fallback(
        candidates: &[&DiscoveredEncoder],
        label: &str,
        mut make_params: impl FnMut(&DiscoveredEncoder) -> VideoParams,
    ) -> StartOutcome {
        let mut last_vulkan_err = None;
        for enc in candidates {
            let (tx, rx) = mpsc::channel(32);
            let (ev_tx, ev_rx) = mpsc::channel(16);
            match VideoPipeline::synthetic(make_params(enc), tx, ev_tx, Arc::new(Notify::new())) {
                Ok(pipe) => {
                    return StartOutcome::Started {
                        pipe: Box::new(pipe),
                        rx,
                        ev_rx,
                    };
                }
                Err(err) if enc.kind == EncoderBackendKind::Vulkan => {
                    eprintln!(
                        "Vulkan encoder {} failed for {label}, trying fallback: {err:#}",
                        enc.factory_name
                    );
                    last_vulkan_err = Some(err);
                }
                Err(err) => {
                    panic!("encoder {} failed to start: {err:#}", enc.factory_name);
                }
            }
        }
        match last_vulkan_err {
            Some(err) => eprintln!("skipping {label} after Vulkan fallback: {err:#}"),
            None => eprintln!("skipping {label}: no candidate encoders"),
        }
        StartOutcome::SkippedVulkan
    }

    async fn assert_opus_framing(
        pipe: &AudioPipeline,
        rx: &mut mpsc::Receiver<EncodedAudioFrame>,
        ev_rx: &mut mpsc::Receiver<PipelineEvent>,
        expected: OpusFrameMs,
        ctx: &str,
    ) {
        let val = pipe.opus_enc.property_value("frame-size");
        let enum_class =
            glib::EnumClass::with_type(val.type_()).expect("opusenc frame-size should be an enum");
        let raw_ev = val.get::<&glib::EnumValue>().expect("enum value");
        let nick = enum_class
            .value(raw_ev.value())
            .expect("known frame-size enum value")
            .nick();
        assert_eq!(nick, expected.gst_nick(), "{ctx}: frame-size nick mismatch");

        // Warm up 1 frame, then sample 5 consecutive frames and check PTS cadence.
        let _ = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{ctx}: timed out waiting for warmup Opus frame"))
            .unwrap_or_else(|| panic!("{ctx}: audio channel closed"));
        let mut pts_samples = Vec::with_capacity(5);
        while pts_samples.len() < 5 {
            tokio::select! {
                ev = ev_rx.recv() => {
                    match ev {
                        Some(ev) => panic!("unexpected audio bus event during {ctx}: {ev:?}"),
                        None => panic!("audio pipeline event channel closed unexpectedly during {ctx}"),
                    }
                }
                res = tokio::time::timeout(Duration::from_secs(4), rx.recv()) => {
                    let f = res
                        .unwrap_or_else(|_| panic!("{ctx}: timed out waiting for Opus frame"))
                        .unwrap_or_else(|| panic!("{ctx}: audio channel closed"));
                    assert!(!f.data.is_empty(), "{ctx}: empty Opus frame");
                    pts_samples.push(f.pts_us);
                }
            }
        }
        let expected_us = i64::from(expected.as_u16()) * 1_000;
        let deltas: Vec<i64> = pts_samples
            .windows(2)
            .map(|w| w[1] as i64 - w[0] as i64)
            .collect();
        let avg_delta = deltas.iter().sum::<i64>() / deltas.len() as i64;
        assert!(
            (avg_delta - expected_us).abs() <= 2_000,
            "{ctx}: expected avg Opus PTS delta ~{expected_us}us, got {avg_delta}us ({deltas:?})"
        );
        assert_no_bus_event(ev_rx, ctx);
    }

    #[tokio::test]
    async fn hardware_midstream_resolution_fps_rate_control_qp_speed_and_codec_rebuild() {
        let reg = EncoderRegistry::discover().expect("discover encoders");
        let supported = reg.supported_codecs();
        if supported.is_empty() {
            return;
        }
        let primary_codec = if reg.has_codec(VideoCodec::H264) {
            VideoCodec::H264
        } else {
            supported[0]
        };

        let primary_candidates: Vec<&DiscoveredEncoder> =
            reg.encoders_for(primary_codec).iter().collect();
        let (mut pipe, mut rx, mut ev_rx) = match start_synthetic_with_vulkan_fallback(
            &primary_candidates,
            &format!("primary {primary_codec:?}"),
            |enc| VideoParams {
                codec: primary_codec,
                codec_generation: 1,
                src_width: Some(1280),
                src_height: Some(720),
                max_width: 1280,
                max_height: 720,
                fps: 30,
                bitrate_kbps: 2_000,
                encoder_factory: Some(enc.factory_name.clone()),
                rate_control: enc.effective_rate_control(RateControlMode::Cbr),
                qp: None,
                speed_preset: None,
            },
        ) {
            StartOutcome::Started { pipe, rx, ev_rx } => (*pipe, rx, ev_rx),
            StartOutcome::SkippedVulkan => return,
        };
        let primary_enc = pipe.encoder_info.clone();
        let initial_rc = pipe.rate_control;

        let mut last_pts = verify_video_pipeline_output(
            &mut rx,
            &mut ev_rx,
            ExpectedVideoFrame {
                generation: 1,
                width: 1280,
                height: 720,
                codec: primary_codec,
                require_delta: true,
            },
            "gen 1 initial 1280x720@30",
        )
        .await;

        // Live bitrate changes.
        for next_br in [4_000u32, 1_200u32] {
            let upd = pipe.set_bitrate(next_br);
            assert_eq!(pipe.bitrate_kbps, next_br);
            if upd == LiveUpdate::Applied {
                if primary_enc.rc_strategy == RateControlStrategy::SvtAv1 {
                    let expected = compute_svtav1_rate_props(pipe.rate_control, next_br, pipe.qp);
                    assert_eq!(
                        read_uint_prop(&pipe.encoder, "target-bitrate"),
                        Some(u64::from(expected.target_bitrate))
                    );
                } else if let Some(ref spec) = primary_enc.bitrate_spec {
                    assert_eq!(
                        read_uint_prop(&pipe.encoder, spec.property),
                        Some(compute_bitrate_value(spec, next_br))
                    );
                }
                last_pts = assert_advancing_frames(
                    &mut rx,
                    &mut ev_rx,
                    last_pts,
                    3,
                    Duration::from_secs(4),
                    &format!("live bitrate={next_br}"),
                )
                .await;
            }
        }

        // Live speed preset change.
        if let Some(ref spec) = primary_enc.speed_spec
            && spec.live
        {
            let cur = spec.default_value;
            let alt = match &spec.kind {
                SpeedPresetKind::Enum(evs) => evs
                    .iter()
                    .map(|(v, _)| *v)
                    .find(|&v| v >= spec.min as i32 && v <= spec.max as i32 && v as u32 != cur)
                    .map(|v| v as u32),
                SpeedPresetKind::Numeric => {
                    if cur < spec.max {
                        Some(cur + 1)
                    } else if cur > spec.min {
                        Some(cur - 1)
                    } else {
                        None
                    }
                }
            };
            if let Some(next_speed) = alt {
                assert_eq!(pipe.set_speed_preset(next_speed), LiveUpdate::Applied);
                last_pts = assert_advancing_frames(
                    &mut rx,
                    &mut ev_rx,
                    last_pts,
                    3,
                    Duration::from_secs(4),
                    &format!("live speed={next_speed}"),
                )
                .await;
            }
        }

        // Live rate-control & QP transitions.
        if can_apply_rate_control_live(&primary_enc, RateControlMode::Cqp)
            && can_apply_rate_control_live(&primary_enc, RateControlMode::Cbr)
            && let Some(ref qp_spec) = primary_enc.qp_spec
            && let Some(qp2) =
                pick_alternate_qp(qp_spec, primary_enc.default_qp().unwrap_or(qp_spec.min))
        {
            let qp1 = primary_enc
                .default_qp()
                .unwrap_or(qp_spec.min)
                .clamp(qp_spec.min, qp_spec.max);
            assert_eq!(
                pipe.set_rate_control(RateControlMode::Cqp, qp1),
                LiveUpdate::Applied
            );
            assert_eq!(pipe.rate_control, RateControlMode::Cqp);
            assert_eq!(pipe.qp, qp1);
            assert_eq!(pipe.set_bitrate(3_300), LiveUpdate::Deferred);
            assert_eq!(pipe.bitrate_kbps, 3_300);
            assert_eq!(pipe.set_qp(qp2), LiveUpdate::Applied);
            assert_eq!(pipe.qp, qp2);
            match qp_spec.props {
                QpProps::Single(prop) => {
                    assert_eq!(read_uint_prop(&pipe.encoder, prop), Some(u64::from(qp2)));
                }
                QpProps::PerFrame { i, p, .. } => {
                    assert_eq!(read_uint_prop(&pipe.encoder, i), Some(u64::from(qp2)));
                    assert_eq!(read_uint_prop(&pipe.encoder, p), Some(u64::from(qp2)));
                }
            }
            last_pts = assert_advancing_frames(
                &mut rx,
                &mut ev_rx,
                last_pts,
                3,
                Duration::from_secs(4),
                "live CQP",
            )
            .await;
            assert_eq!(
                pipe.set_rate_control(RateControlMode::Cbr, qp2),
                LiveUpdate::Applied
            );
            assert_eq!(pipe.rate_control, RateControlMode::Cbr);
            if let Some(ref spec) = primary_enc.bitrate_spec
                && primary_enc.rc_strategy != RateControlStrategy::SvtAv1
            {
                assert_eq!(
                    read_uint_prop(&pipe.encoder, spec.property),
                    Some(compute_bitrate_value(spec, 3_300))
                );
            }
            last_pts = assert_advancing_frames(
                &mut rx,
                &mut ev_rx,
                last_pts,
                3,
                Duration::from_secs(4),
                "live return to CBR",
            )
            .await;
        }

        // Live generation bump.
        pipe.set_codec_generation(7);
        let gen7 = recv_video_matching(
            &mut rx,
            &mut ev_rx,
            Duration::from_secs(4),
            "live gen 7 bump",
            |f| f.codec_generation == 7 && f.pts_us > last_pts,
        )
        .await;
        assert_eq!(gen7.codec_generation, 7);
        assert_no_bus_event(&mut ev_rx, "live gen 7 bump");
        pipe.stop().await;

        // Midstream resolution & FPS rebuild: 1280x720@30 -> 640x360@60.
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: primary_codec,
                codec_generation: 8,
                src_width: Some(1280),
                src_height: Some(720),
                max_width: 640,
                max_height: 360,
                fps: 60,
                bitrate_kbps: 2_000,
                encoder_factory: Some(primary_enc.factory_name.clone()),
                rate_control: initial_rc,
                qp: None,
                speed_preset: None,
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        )
        .expect("640x360@60 rebuild should start");
        assert_eq!(pipe.fps, 60);
        let pts8 = verify_video_pipeline_output(
            &mut rx,
            &mut ev_rx,
            ExpectedVideoFrame {
                generation: 8,
                width: 640,
                height: 360,
                codec: primary_codec,
                require_delta: true,
            },
            "gen 8 rebuild 640x360@60",
        )
        .await;
        let _ = assert_advancing_frames(
            &mut rx,
            &mut ev_rx,
            pts8,
            3,
            Duration::from_secs(4),
            "gen 8 advancing 60fps",
        )
        .await;
        pipe.stop().await;

        // Midstream rebuild back to 1280x720@24.
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: primary_codec,
                codec_generation: 9,
                src_width: Some(1280),
                src_height: Some(720),
                max_width: 1280,
                max_height: 720,
                fps: 24,
                bitrate_kbps: 2_000,
                encoder_factory: Some(primary_enc.factory_name.clone()),
                rate_control: initial_rc,
                qp: None,
                speed_preset: None,
            },
            tx,
            ev_tx,
            Arc::new(Notify::new()),
        )
        .expect("1280x720@24 rebuild should start");
        assert_eq!(pipe.fps, 24);
        let _ = verify_video_pipeline_output(
            &mut rx,
            &mut ev_rx,
            ExpectedVideoFrame {
                generation: 9,
                width: 1280,
                height: 720,
                codec: primary_codec,
                require_delta: true,
            },
            "gen 9 rebuild 1280x720@24",
        )
        .await;
        pipe.stop().await;

        // Midstream codec switch to a second available codec.
        if let Some(&second_codec) = supported.iter().find(|&&c| c != primary_codec) {
            let second_candidates: Vec<&DiscoveredEncoder> =
                reg.encoders_for(second_codec).iter().collect();
            if let StartOutcome::Started {
                pipe,
                mut rx,
                mut ev_rx,
            } = start_synthetic_with_vulkan_fallback(
                &second_candidates,
                &format!("second codec {second_codec:?}"),
                |enc| VideoParams {
                    codec: second_codec,
                    codec_generation: 10,
                    src_width: Some(640),
                    src_height: Some(360),
                    max_width: 640,
                    max_height: 360,
                    fps: 30,
                    bitrate_kbps: 2_000,
                    encoder_factory: Some(enc.factory_name.clone()),
                    rate_control: enc.effective_rate_control(RateControlMode::Cbr),
                    qp: None,
                    speed_preset: None,
                },
            ) {
                let _ = verify_video_pipeline_output(
                    &mut rx,
                    &mut ev_rx,
                    ExpectedVideoFrame {
                        generation: 10,
                        width: 640,
                        height: 360,
                        codec: second_codec,
                        require_delta: false,
                    },
                    "gen 10 second codec",
                )
                .await;
                pipe.stop().await;
            }
        }

        // Midstream alternate encoder switch for the primary codec.
        let alt_candidates: Vec<&DiscoveredEncoder> = reg
            .encoders_for(primary_codec)
            .iter()
            .filter(|e| e.factory_name != primary_enc.factory_name)
            .collect();
        if !alt_candidates.is_empty()
            && let StartOutcome::Started {
                pipe,
                mut rx,
                mut ev_rx,
            } = start_synthetic_with_vulkan_fallback(
                &alt_candidates,
                &format!("alt encoder for {primary_codec:?}"),
                |enc| VideoParams {
                    codec: primary_codec,
                    codec_generation: 11,
                    src_width: Some(640),
                    src_height: Some(360),
                    max_width: 640,
                    max_height: 360,
                    fps: 30,
                    bitrate_kbps: 2_000,
                    encoder_factory: Some(enc.factory_name.clone()),
                    rate_control: enc.effective_rate_control(RateControlMode::Cbr),
                    qp: None,
                    speed_preset: None,
                },
            )
        {
            let alt_name = pipe.encoder_info.factory_name.clone();
            let _ = verify_video_pipeline_output(
                &mut rx,
                &mut ev_rx,
                ExpectedVideoFrame {
                    generation: 11,
                    width: 640,
                    height: 360,
                    codec: primary_codec,
                    require_delta: false,
                },
                &format!("gen 11 alt encoder {alt_name}"),
            )
            .await;
            pipe.stop().await;
        }
    }

    #[tokio::test]
    async fn opusenc_midstream_bitrate_and_frame_ms_rebuilds() {
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let pipe = AudioPipeline::synthetic(128_000, OpusFrameMs::Ms20, tx, ev_tx)
            .expect("opusenc synthetic pipeline should start");
        assert_opus_framing(
            &pipe,
            &mut rx,
            &mut ev_rx,
            OpusFrameMs::Ms20,
            "initial 20ms",
        )
        .await;

        let mut last_pts = 0u64;
        for (req, expected) in [
            (64_000u32, 64_000i32),
            (256_000u32, 256_000i32),
            (0u32, MIN_AUDIO_BITRATE_BPS as i32),
            (999_999u32, MAX_AUDIO_BITRATE_BPS as i32),
            (128_000u32, 128_000i32),
        ] {
            pipe.set_bitrate(req);
            assert_eq!(pipe.opus_enc.property::<i32>("bitrate"), expected);
            while let Ok(f) = rx.try_recv() {
                last_pts = last_pts.max(f.pts_us);
            }
            let mut got = 0usize;
            while got < 3 {
                let frame = tokio::time::timeout(Duration::from_secs(4), rx.recv())
                    .await
                    .expect("timed out waiting for Opus frame after bitrate change")
                    .expect("audio channel closed");
                assert!(!frame.data.is_empty());
                if frame.pts_us > last_pts {
                    last_pts = frame.pts_us;
                    got += 1;
                }
            }
            assert_no_bus_event(&mut ev_rx, &format!("opus bitrate={req}"));
        }
        pipe.stop().await;

        // Midstream rebuild with 10ms Opus frames.
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let pipe10 =
            AudioPipeline::synthetic_with_generation(128_000, OpusFrameMs::Ms10, 2, tx, ev_tx)
                .expect("opusenc 10ms rebuild should start");
        assert_opus_framing(
            &pipe10,
            &mut rx,
            &mut ev_rx,
            OpusFrameMs::Ms10,
            "rebuild 10ms",
        )
        .await;
        pipe10.stop().await;
    }
}
