#![cfg(target_os = "linux")]

use std::fmt::Write as _;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use qs_proto::{
    VideoCodec, av1_codec_string_from_obu, h264_codec_string_from_annexb,
    h265_codec_string_from_annexb,
};
use qs_sender::config::RateControlMode;
use qs_sender::encoder::{EncoderBackendKind, EncoderRegistry, QpSpec};
use qs_sender::pipeline::{
    EncodedVideoFrame, LiveUpdate, PipelineEvent, VideoParams, VideoPipeline,
};
use tokio::sync::{Notify, mpsc};

fn expected_prefix(codec: VideoCodec) -> &'static str {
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

fn pick_alternate_qp(spec: &QpSpec, cur: u32) -> Option<u32> {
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

fn check_bus_events(ev_rx: &mut mpsc::Receiver<PipelineEvent>) -> Option<PipelineEvent> {
    ev_rx.try_recv().ok()
}

fn record_failure(
    status_issues: &mut Vec<String>,
    failures: &mut Vec<String>,
    factory: &str,
    short_label: &str,
    detail: String,
) {
    status_issues.push(short_label.to_string());
    failures.push(format!("{factory}: {detail}"));
}

#[derive(Debug)]
enum WaitKeyframeError {
    Timeout,
    BusEvent(PipelineEvent),
    EventChannelClosed,
    VideoChannelClosed,
    StaleKeyframe { pts_us: u64, last_pts: u64 },
}

impl std::fmt::Display for WaitKeyframeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out waiting for keyframe"),
            Self::BusEvent(ev) => write!(f, "bus event: {ev:?}"),
            Self::EventChannelClosed => write!(f, "pipeline event channel closed unexpectedly"),
            Self::VideoChannelClosed => write!(f, "video channel closed"),
            Self::StaleKeyframe { pts_us, last_pts } => {
                write!(f, "stale keyframe pts={pts_us} < last_pts={last_pts}")
            }
        }
    }
}

async fn wait_keyframe_checked(
    rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    ev_rx: &mut mpsc::Receiver<PipelineEvent>,
    timeout: Duration,
) -> Result<EncodedVideoFrame, WaitKeyframeError> {
    if let Some(ev) = check_bus_events(ev_rx) {
        return Err(WaitKeyframeError::BusEvent(ev));
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err(WaitKeyframeError::Timeout);
        }
        tokio::select! {
            ev = ev_rx.recv() => {
                match ev {
                    Some(ev) => return Err(WaitKeyframeError::BusEvent(ev)),
                    None => return Err(WaitKeyframeError::EventChannelClosed),
                }
            }
            res = tokio::time::timeout(remain, rx.recv()) => {
                match res {
                    Ok(Some(frame)) if frame.is_keyframe => return Ok(frame),
                    Ok(Some(_)) => continue,
                    Ok(None) => return Err(WaitKeyframeError::VideoChannelClosed),
                    Err(_) => return Err(WaitKeyframeError::Timeout),
                }
            }
        }
    }
}

async fn assert_advancing_frames_checked(
    rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    ev_rx: &mut mpsc::Receiver<PipelineEvent>,
    prev_pts_hint: u64,
    min_frames: usize,
    timeout: Duration,
) -> Result<u64, String> {
    let mut max_seen = prev_pts_hint;
    while let Ok(f) = rx.try_recv() {
        max_seen = max_seen.max(f.pts_us);
    }
    if let Some(ev) = check_bus_events(ev_rx) {
        return Err(format!("bus event: {ev:?}"));
    }
    let mut got = 0usize;
    let deadline = tokio::time::Instant::now() + timeout;
    while got < min_frames {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return Err(format!(
                "timed out waiting for advancing frame {}/{min_frames}",
                got + 1
            ));
        }
        tokio::select! {
            ev = ev_rx.recv() => {
                match ev {
                    Some(ev) => return Err(format!("bus event: {ev:?}")),
                    None => return Err("pipeline event channel closed unexpectedly".into()),
                }
            }
            res = tokio::time::timeout(remain, rx.recv()) => {
                match res {
                    Ok(Some(f)) if f.pts_us > max_seen => {
                        max_seen = f.pts_us;
                        got += 1;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => return Err("video channel closed".into()),
                    Err(_) => return Err(format!("timed out waiting for advancing frame {}/{min_frames}", got + 1)),
                }
            }
        }
    }
    if let Some(ev) = check_bus_events(ev_rx) {
        return Err(format!("bus event: {ev:?}"));
    }
    Ok(max_seen)
}

#[tokio::test]
async fn hardware_gpu_encoder_capability_matrix() {
    let reg = EncoderRegistry::discover().expect("encoder discovery failed");
    let mut rows = String::new();
    rows.push_str(
        "| Encoder | Codec | Backend | RC Modes Tested | Live BR | Live QP | Speed | PLI | Status |\n",
    );
    rows.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");

    let mut failures = Vec::new();
    let mut all_encoders = Vec::new();
    for codec in VideoCodec::ALL {
        all_encoders.extend(reg.encoders_for(codec).iter().cloned());
    }

    for enc in all_encoders {
        let (tx, mut rx) = mpsc::channel(32);
        let (ev_tx, mut ev_rx) = mpsc::channel(16);
        let base_params = VideoParams {
            codec: enc.codec,
            codec_generation: 1,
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
        };

        let mut pipe =
            match VideoPipeline::synthetic(base_params.clone(), tx, ev_tx, Arc::new(Notify::new()))
            {
                Ok(p) => p,
                Err(err) if enc.kind == EncoderBackendKind::Vulkan => {
                    let _ = writeln!(
                        rows,
                        "| `{}` | {} | {} | — | — | — | — | — | SKIP (Vulkan unavailable: {err}) |",
                        enc.factory_name,
                        enc.codec.display_name(),
                        enc.kind.label()
                    );
                    continue;
                }
                Err(err) => {
                    failures.push(format!(
                        "{}: failed to build pipeline: {err:#}",
                        enc.factory_name
                    ));
                    let _ = writeln!(
                        rows,
                        "| `{}` | {} | {} | — | — | — | — | — | FAIL (build: {err}) |",
                        enc.factory_name,
                        enc.codec.display_name(),
                        enc.kind.label()
                    );
                    continue;
                }
            };

        let mut status_issues: Vec<String> = Vec::new();
        let mut last_pts = 0u64;
        match wait_keyframe_checked(&mut rx, &mut ev_rx, Duration::from_secs(6)).await {
            Ok(kf)
                if !kf.data.is_empty()
                    && kf.codec_string.starts_with(expected_prefix(enc.codec))
                    && verify_codec_parser(enc.codec, &kf.data) =>
            {
                last_pts = kf.pts_us;
            }
            Ok(kf) => {
                record_failure(
                    &mut status_issues,
                    &mut failures,
                    &enc.factory_name,
                    "bad keyframe",
                    format!(
                        "unexpected keyframe codec_string={:?} len={}",
                        kf.codec_string,
                        kf.data.len()
                    ),
                );
            }
            Err(err) => {
                record_failure(
                    &mut status_issues,
                    &mut failures,
                    &enc.factory_name,
                    "no keyframe",
                    err.to_string(),
                );
            }
        }

        let live_br = pipe.set_bitrate(1_500);
        if let Some(ev) = check_bus_events(&mut ev_rx) {
            record_failure(
                &mut status_issues,
                &mut failures,
                &enc.factory_name,
                "br bus",
                format!("bus event after set_bitrate: {ev:?}"),
            );
        }
        let live_qp = enc
            .default_qp()
            .map(|qp| format!("{:?}", pipe.set_qp(qp)))
            .unwrap_or_else(|| "N/A".into());
        if let Some(ev) = check_bus_events(&mut ev_rx) {
            record_failure(
                &mut status_issues,
                &mut failures,
                &enc.factory_name,
                "qp bus",
                format!("bus event after set_qp: {ev:?}"),
            );
        }
        let speed = enc
            .default_speed()
            .map(|sp| format!("{:?}", pipe.set_speed_preset(sp)))
            .unwrap_or_else(|| "N/A".into());
        if let Some(ev) = check_bus_events(&mut ev_rx) {
            record_failure(
                &mut status_issues,
                &mut failures,
                &enc.factory_name,
                "speed bus",
                format!("bus event after set_speed_preset: {ev:?}"),
            );
        }

        // Exercise every advertised RateControlMode (live or via pipeline rebuild).
        let mut rc_results = Vec::new();
        for &mode in &enc.rate_control_modes {
            let qp = enc.default_qp().unwrap_or(26);
            match pipe.set_rate_control(mode, qp) {
                LiveUpdate::Applied => {
                    let mut mode_ok = true;
                    if mode.uses_qp()
                        && let Some(ref spec) = enc.qp_spec
                        && let Some(qp_alt) = pick_alternate_qp(spec, qp)
                    {
                        let qp_upd = pipe.set_qp(qp_alt);
                        if qp_upd != LiveUpdate::Applied {
                            record_failure(
                                &mut status_issues,
                                &mut failures,
                                &enc.factory_name,
                                &format!("{} qp", mode.display_name()),
                                format!(
                                    "expected LiveUpdate::Applied for set_qp({qp_alt}) in {}, got {qp_upd:?}",
                                    mode.display_name()
                                ),
                            );
                            mode_ok = false;
                        }
                    }
                    match assert_advancing_frames_checked(
                        &mut rx,
                        &mut ev_rx,
                        last_pts,
                        2,
                        Duration::from_secs(4),
                    )
                    .await
                    {
                        Ok(pts) => last_pts = pts,
                        Err(err) => {
                            record_failure(
                                &mut status_issues,
                                &mut failures,
                                &enc.factory_name,
                                &format!("{} live", mode.display_name()),
                                format!("live switch to {} failed: {err}", mode.display_name()),
                            );
                            mode_ok = false;
                        }
                    }
                    rc_results.push(if mode_ok {
                        format!("{}(live)", mode.display_name())
                    } else {
                        format!("{}(FAIL)", mode.display_name())
                    });
                }
                LiveUpdate::Deferred => rc_results.push(format!("{}(def)", mode.display_name())),
                LiveUpdate::NeedsRebuild => {
                    let (rtx, mut rrx) = mpsc::channel(16);
                    let (rev_tx, mut rev_rx) = mpsc::channel(8);
                    let mut p2 = base_params.clone();
                    p2.rate_control = mode;
                    p2.qp = enc.default_qp();
                    match VideoPipeline::synthetic(p2, rtx, rev_tx, Arc::new(Notify::new())) {
                        Ok(rb) => {
                            let res = wait_keyframe_checked(
                                &mut rrx,
                                &mut rev_rx,
                                Duration::from_secs(5),
                            )
                            .await;
                            let bus_after = check_bus_events(&mut rev_rx);
                            rb.stop().await;
                            match (res, bus_after) {
                                (Ok(_), None) => {
                                    rc_results.push(format!("{}(rb)", mode.display_name()));
                                }
                                (Err(err), _) => {
                                    record_failure(
                                        &mut status_issues,
                                        &mut failures,
                                        &enc.factory_name,
                                        &format!("{} rb", mode.display_name()),
                                        format!(
                                            "rebuild for {} failed: {err}",
                                            mode.display_name()
                                        ),
                                    );
                                    rc_results.push(format!("{}(FAIL)", mode.display_name()));
                                }
                                (_, Some(ev)) => {
                                    record_failure(
                                        &mut status_issues,
                                        &mut failures,
                                        &enc.factory_name,
                                        &format!("{} rb bus", mode.display_name()),
                                        format!(
                                            "rebuild for {} emitted bus event: {ev:?}",
                                            mode.display_name()
                                        ),
                                    );
                                    rc_results.push(format!("{}(FAIL)", mode.display_name()));
                                }
                            }
                        }
                        Err(err) => {
                            record_failure(
                                &mut status_issues,
                                &mut failures,
                                &enc.factory_name,
                                &format!("{} rb", mode.display_name()),
                                format!("rebuild for {} failed: {err:#}", mode.display_name()),
                            );
                            rc_results.push(format!("{}(FAIL)", mode.display_name()));
                        }
                    }
                }
            }
        }

        // Ensure pipeline continues producing advancing frames after all live mode switches before PLI.
        match assert_advancing_frames_checked(
            &mut rx,
            &mut ev_rx,
            last_pts,
            2,
            Duration::from_secs(4),
        )
        .await
        {
            Ok(pts) => last_pts = pts,
            Err(err) => {
                record_failure(
                    &mut status_issues,
                    &mut failures,
                    &enc.factory_name,
                    "stalled",
                    format!("stalled before PLI after live updates: {err}"),
                );
            }
        }

        // Verify PLI produces a fresh keyframe without bus errors.
        while let Ok(f) = rx.try_recv() {
            last_pts = last_pts.max(f.pts_us);
        }
        pipe.force_keyframe();
        let pli_res = wait_keyframe_checked(&mut rx, &mut ev_rx, Duration::from_secs(5))
            .await
            .and_then(|kf| {
                if kf.pts_us >= last_pts {
                    Ok(kf)
                } else {
                    Err(WaitKeyframeError::StaleKeyframe {
                        pts_us: kf.pts_us,
                        last_pts,
                    })
                }
            });
        let pli_ok = pli_res.is_ok();
        if let Err(ref err) = pli_res
            && !(enc.kind == EncoderBackendKind::Software
                && matches!(err, WaitKeyframeError::Timeout))
        {
            record_failure(
                &mut status_issues,
                &mut failures,
                &enc.factory_name,
                "PLI",
                format!("PLI failed: {err}"),
            );
        }
        if let Some(ev) = check_bus_events(&mut ev_rx) {
            record_failure(
                &mut status_issues,
                &mut failures,
                &enc.factory_name,
                "PLI bus",
                format!("bus event after PLI: {ev:?}"),
            );
        }
        pipe.stop().await;

        let status = if status_issues.is_empty() {
            "PASS".to_string()
        } else {
            format!("FAIL ({})", status_issues.join("; "))
        };
        let _ = writeln!(
            rows,
            "| `{}` | {} | {} | {} | `{:?}` | `{}` | `{}` | {} | {} |",
            enc.factory_name,
            enc.codec.display_name(),
            enc.kind.label(),
            rc_results.join(", "),
            live_br,
            live_qp,
            speed,
            if pli_ok { "PASS" } else { "NO" },
            status,
        );
    }

    println!("\n### GPU / Encoder Capability Matrix\n\n{rows}");
    if let Ok(md_path) = std::env::var("QS_GPU_MATRIX_MD") {
        let _ = fs::write(
            &md_path,
            format!("### GPU / Encoder Capability Matrix\n\n{rows}\n"),
        );
    }
    assert!(
        failures.is_empty(),
        "GPU encoder matrix failures:\n{}",
        failures.join("\n")
    );
}
