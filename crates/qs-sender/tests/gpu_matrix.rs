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
use qs_sender::encoder::{EncoderBackendKind, EncoderRegistry};
use qs_sender::pipeline::{LiveUpdate, VideoParams, VideoPipeline};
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

async fn wait_keyframe(
    rx: &mut mpsc::Receiver<qs_sender::pipeline::EncodedVideoFrame>,
    timeout: Duration,
) -> Option<qs_sender::pipeline::EncodedVideoFrame> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return None;
        }
        match tokio::time::timeout(remain, rx.recv()).await {
            Ok(Some(frame)) if frame.is_keyframe => return Some(frame),
            Ok(Some(_)) => continue,
            _ => return None,
        }
    }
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
        let (ev_tx, _ev_rx) = mpsc::channel(16);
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

        let mut status = "PASS".to_string();
        let first = wait_keyframe(&mut rx, Duration::from_secs(6)).await;
        match first {
            Some(kf)
                if !kf.data.is_empty()
                    && kf.codec_string.starts_with(expected_prefix(enc.codec))
                    && verify_codec_parser(enc.codec, &kf.data) => {}
            Some(kf) => {
                let msg = format!(
                    "{}: unexpected keyframe codec_string={:?} len={}",
                    enc.factory_name,
                    kf.codec_string,
                    kf.data.len()
                );
                failures.push(msg.clone());
                status = format!("FAIL ({msg})");
            }
            None => {
                let msg = format!("{}: timed out waiting for first keyframe", enc.factory_name);
                failures.push(msg.clone());
                status = "FAIL (no keyframe)".into();
            }
        }

        let live_br = pipe.set_bitrate(1_500);
        let live_qp = enc
            .default_qp()
            .map(|qp| format!("{:?}", pipe.set_qp(qp)))
            .unwrap_or_else(|| "N/A".into());
        let speed = enc
            .default_speed()
            .map(|sp| format!("{:?}", pipe.set_speed_preset(sp)))
            .unwrap_or_else(|| "N/A".into());

        // Exercise every advertised RateControlMode (live or via pipeline rebuild).
        let mut rc_results = Vec::new();
        for &mode in &enc.rate_control_modes {
            let qp = enc.default_qp().unwrap_or(26);
            match pipe.set_rate_control(mode, qp) {
                LiveUpdate::Applied => rc_results.push(format!("{}(live)", mode.display_name())),
                LiveUpdate::Deferred => rc_results.push(format!("{}(def)", mode.display_name())),
                LiveUpdate::NeedsRebuild => {
                    let (rtx, mut rrx) = mpsc::channel(16);
                    let (rev_tx, _rev_rx) = mpsc::channel(8);
                    let mut p2 = base_params.clone();
                    p2.rate_control = mode;
                    p2.qp = enc.default_qp();
                    match VideoPipeline::synthetic(p2, rtx, rev_tx, Arc::new(Notify::new())) {
                        Ok(rb) => {
                            let ok = wait_keyframe(&mut rrx, Duration::from_secs(5))
                                .await
                                .is_some();
                            rb.stop().await;
                            if ok {
                                rc_results.push(format!("{}(rb)", mode.display_name()));
                            } else {
                                failures.push(format!(
                                    "{}: rebuild for {} produced no keyframe",
                                    enc.factory_name,
                                    mode.display_name()
                                ));
                                status = format!("FAIL ({} rb no kf)", mode.display_name());
                                rc_results.push(format!("{}(FAIL)", mode.display_name()));
                            }
                        }
                        Err(err) => {
                            failures.push(format!(
                                "{}: rebuild for {} failed: {err:#}",
                                enc.factory_name,
                                mode.display_name()
                            ));
                            status = format!("FAIL ({} rb)", mode.display_name());
                            rc_results.push(format!("{}(FAIL)", mode.display_name()));
                        }
                    }
                }
            }
        }

        // Verify PLI produces a fresh keyframe.
        while rx.try_recv().is_ok() {}
        pipe.force_keyframe();
        let pli_ok = wait_keyframe(&mut rx, Duration::from_secs(5))
            .await
            .is_some();
        if !pli_ok && enc.kind != EncoderBackendKind::Software {
            failures.push(format!(
                "{}: PLI did not yield a keyframe",
                enc.factory_name
            ));
            status = "FAIL (PLI)".into();
        }
        pipe.stop().await;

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
