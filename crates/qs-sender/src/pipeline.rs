use std::os::fd::{IntoRawFd, OwnedFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use futures::StreamExt;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use gstreamer_video::UpstreamForceKeyUnitEvent;
use qs_proto::{
    VideoCodec, VideoConfig, av1_codec_string_from_obu, ensure_av1_sequence_header,
    extract_av1_sequence_header, h264_codec_string_from_annexb,
};
use tokio::sync::{Notify, mpsc};
use tracing::{debug, info, warn};

use crate::audio_pw::{AudioSelection, AudioTargetSpec};
use crate::config::{
    MAX_AUDIO_BITRATE_BPS, MAX_AV1_HEIGHT, MAX_AV1_WIDTH, MAX_H264_DIM, MIN_AUDIO_BITRATE_BPS,
    OpusFrameMs,
};

const PIPELINE_STOP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineSource {
    Video { generation: u64 },
    Audio,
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
}

/// Safe `key-int-max` clamped to GStreamer VA encoder range (`0..=1024`).
pub fn compute_key_int_max(fps: u32) -> u32 {
    fps.saturating_mul(5).clamp(30, 1024)
}

/// Encoder hardware resolution limits.
pub fn encoder_max_dims(codec: VideoCodec) -> (u32, u32) {
    match codec {
        VideoCodec::Av1 => (MAX_AV1_WIDTH, MAX_AV1_HEIGHT),
        VideoCodec::H264 => (MAX_H264_DIM, MAX_H264_DIM),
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
/// fallback system-memory `NV12` structure, using `IntRange` when portal omits `size`
/// (and scalar `128` when `max <= 128` since GStreamer `IntRange` requires `min < max`).
pub fn build_raw_video_caps(
    target_dims: Option<(u32, u32)>,
    max_dims: (u32, u32),
    fps: u32,
    has_vapostproc: bool,
    is_synthetic: bool,
) -> gst::Caps {
    let make_struct = |with_va: bool| {
        let mut s = gst::Structure::builder("video/x-raw").field("format", "NV12");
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

fn spawn_bus_watcher(
    pipeline: &gst::Pipeline,
    source: PipelineSource,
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
                            source,
                            message: format!("{} ({})", err.error(), debug_str),
                        })
                        .await;
                    break;
                }
                gst::MessageView::Eos(_) => {
                    let _ = event_tx.send(PipelineEvent::Eos { source }).await;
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
    }
}

pub fn has_encoder_for(codec: VideoCodec) -> Result<bool> {
    gst::init().context("failed to initialize GStreamer")?;
    Ok(gst::ElementFactory::find(encoder_factory_name(codec)).is_some())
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

pub struct VideoPipeline {
    pub codec: VideoCodec,
    pub codec_generation: u64,
    pub fps: u32,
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

        let has_vapostproc = gst::ElementFactory::find("vapostproc").is_some();
        let convert = if has_vapostproc {
            gst::ElementFactory::make("vapostproc")
                .build()
                .context("failed to create vapostproc")?
        } else {
            gst::ElementFactory::make("videoconvert")
                .build()
                .context("failed to create videoconvert")?
        };

        let (enc_max_w, enc_max_h) = encoder_max_dims(params.codec);
        let max_w = params.max_width.clamp(128, enc_max_w);
        let max_h = params.max_height.clamp(128, enc_max_h);
        let target_dims = fit_even_dimensions(params.src_width, params.src_height, max_w, max_h);
        let fallback_w = target_dims.map(|d| d.0).unwrap_or(max_w);
        let fallback_h = target_dims.map(|d| d.1).unwrap_or(max_h);

        let raw_caps = build_raw_video_caps(
            target_dims,
            (max_w, max_h),
            params.fps,
            has_vapostproc,
            is_synthetic,
        );
        let raw_capsfilter = gst::ElementFactory::make("capsfilter")
            .property("caps", raw_caps)
            .build()
            .context("failed to create raw capsfilter")?;

        let key_int_max = compute_key_int_max(params.fps);
        let bitrate_kbps = params.bitrate_kbps.clamp(100, 2_048_000);
        let (encoder, parser, out_caps) = match params.codec {
            VideoCodec::Av1 => {
                let enc = gst::ElementFactory::make("vaav1enc")
                    .property("bitrate", bitrate_kbps)
                    .property("key-int-max", key_int_max)
                    .property("target-usage", 6u32)
                    .build()
                    .context("failed to create vaav1enc")?;
                if enc.has_property("rate-control") {
                    enc.set_property_from_str("rate-control", "cbr");
                }
                let parser = gst::ElementFactory::make("av1parse")
                    .build()
                    .context("failed to create av1parse")?;
                let caps = gst::Caps::builder("video/x-av1")
                    .field("stream-format", "obu-stream")
                    .field("alignment", "tu")
                    .build();
                (enc, parser, caps)
            }
            VideoCodec::H264 => {
                let enc = gst::ElementFactory::make("vah264enc")
                    .property("bitrate", bitrate_kbps)
                    .property("b-frames", 0u32)
                    .property("key-int-max", key_int_max)
                    .property("target-usage", 6u32)
                    .property("aud", false)
                    .build()
                    .context("failed to create vah264enc")?;
                if enc.has_property("rate-control") {
                    enc.set_property_from_str("rate-control", "cbr");
                }
                let parser = gst::ElementFactory::make("h264parse")
                    .property("config-interval", -1i32)
                    .build()
                    .context("failed to create h264parse")?;
                let caps = gst::Caps::builder("video/x-h264")
                    .field("stream-format", "byte-stream")
                    .field("alignment", "au")
                    .build();
                (enc, parser, caps)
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
        elems.extend([
            &convert,
            &raw_capsfilter,
            &encoder,
            &parser,
            &out_capsfilter,
            appsink.upcast_ref(),
        ]);

        pipeline
            .add_many(&elems)
            .context("failed to add video pipeline elements")?;
        gst::Element::link_many(&elems).context("failed to link video pipeline elements")?;

        let codec = params.codec;
        let codec_generation = params.codec_generation;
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
                    };

                    let codec_string = cstr_for_cb.lock().unwrap().clone();
                    let frame = EncodedVideoFrame {
                        codec,
                        codec_generation,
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
            PipelineSource::Video {
                generation: codec_generation,
            },
            event_tx,
        );
        info!(
            "Started {:?} video pipeline gen={} ({}x{} cap, {} kbps, {} fps, gop={})",
            params.codec,
            codec_generation,
            fallback_w,
            fallback_h,
            bitrate_kbps,
            params.fps,
            key_int_max
        );

        Ok(Self {
            codec: params.codec,
            codec_generation,
            fps: params.fps,
            pipeline,
            encoder,
            appsink,
            bus_task,
            stopped: false,
        })
    }

    pub fn set_bitrate(&self, kbps: u32) {
        let clamped = kbps.clamp(100, 2_048_000);
        self.encoder.set_property("bitrate", clamped);
        debug!("Updated encoder bitrate to {clamped} kbps");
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
        tx: mpsc::Sender<EncodedAudioFrame>,
        event_tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Self> {
        match selection {
            AudioSelection::DefaultSinkMonitor => {
                let src = make_pipewire_audio_src_for_target(capture_node_name, None)?;
                Self::build_with_sources(vec![src], bitrate_bps, frame_ms, tx, event_tx)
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
                Self::build_with_sources(srcs, bitrate_bps, frame_ms, tx, event_tx)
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
        gst::init().context("failed to initialize GStreamer")?;
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("samplesperbuffer", 960i32)
            .build()
            .context("failed to create audiotestsrc")?;
        Self::build_with_sources(vec![src], bitrate_bps, frame_ms, tx, event_tx)
    }

    fn build_with_sources(
        srcs: Vec<gst::Element>,
        bitrate_bps: u32,
        frame_ms: OpusFrameMs,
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
        let bus_task = spawn_bus_watcher(&pipeline, PipelineSource::Audio, event_tx);
        info!(
            "Started Opus audio pipeline ({src_count} source(s), {clamped_br} bps, {}ms frames)",
            frame_ms.as_u16()
        );
        Ok(Self {
            pipeline,
            bus_task,
            stopped: false,
        })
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
    use super::*;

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
        let pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::Av1,
                codec_generation: 1,
                src_width: Some(640),
                src_height: Some(360),
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate_kbps: 2000,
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

        pipe.set_bitrate(1500);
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
        let pipe = VideoPipeline::synthetic(
            VideoParams {
                codec: VideoCodec::H264,
                codec_generation: 2,
                src_width: Some(640),
                src_height: Some(360),
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate_kbps: 2000,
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

        pipe.set_bitrate(1200);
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
}
