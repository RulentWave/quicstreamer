#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use qs_proto::SessionEpoch;
use qs_sender::config::RateControlMode;
use qs_sender::encoder::EncoderRegistry;
use qs_sender::pipeline::{PipelineEvent, VideoCaptureSource, VideoParams, VideoPipeline};
use tokio::sync::{Notify, mpsc};

enum EncoderOutcome {
    Passed { keyframe_bytes: usize },
    Skipped(String),
    Failed(String),
}

async fn wait_for_keyframe(
    vrx: &mut mpsc::Receiver<qs_sender::pipeline::EncodedVideoFrame>,
    erx: &mut mpsc::Receiver<PipelineEvent>,
) -> Result<usize, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut saw_any = false;
    while tokio::time::Instant::now() < deadline {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::select! {
            ev = erx.recv() => match ev {
                Some(PipelineEvent::Error { message, .. }) => {
                    return Err(format!("pipeline bus error: {message}"));
                }
                Some(PipelineEvent::Eos { .. }) => {
                    return Err("pipeline emitted EOS before keyframe".into());
                }
                None => return Err("pipeline event channel closed before keyframe".into()),
            },
            recv = tokio::time::timeout(remain, vrx.recv()) => match recv {
                Ok(Some(f)) if !f.data.is_empty() => {
                    saw_any = true;
                    if f.is_keyframe {
                        return Ok(f.data.len());
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => return Err("video channel closed before keyframe".into()),
                Err(_) => {
                    return Err(if saw_any {
                        "timed out waiting for keyframe (only delta frames received)".into()
                    } else {
                        "timed out waiting for any frame".into()
                    });
                }
            }
        }
    }
    Err("timed out waiting for keyframe".into())
}

#[tokio::test]
async fn hardware_gpu_encoder_matrix_emits_keyframe_and_stops_cleanly() {
    let registry = EncoderRegistry::discover().unwrap();
    let codecs = registry.supported_codecs();
    if codecs.is_empty() {
        println!("No supported video encoders discovered; skipping matrix.");
        return;
    }

    let mut rows: Vec<(String, String, String, EncoderOutcome)> = Vec::new();
    let mut passed = 0usize;
    let mut failed: Vec<String> = Vec::new();

    for codec in codecs {
        for enc in registry.encoders_for(codec) {
            println!(
                "Testing {} ({}) [{}]...",
                enc.factory_name,
                codec.display_name(),
                enc.kind.label()
            );
            let (vtx, mut vrx) = mpsc::channel(16);
            let (etx, mut erx) = mpsc::channel(8);
            let pli = Arc::new(Notify::new());
            let params = VideoParams {
                codec,
                session_epoch: SessionEpoch(1),
                src_width: Some(640),
                src_height: Some(360),
                max_width: 640,
                max_height: 360,
                fps: 30,
                bitrate_kbps: 4_000,
                encoder_factory: Some(enc.factory_name.clone()),
                rate_control: enc.effective_rate_control(RateControlMode::Cbr),
                qp: enc.default_qp(),
                speed_preset: enc.default_speed(),
            };
            let outcome = match VideoPipeline::start(
                VideoCaptureSource::Synthetic {
                    width: 640,
                    height: 360,
                    source_fps: 30,
                },
                &params,
                vtx,
                pli,
                etx,
            ) {
                Ok(pipe) => {
                    let res = wait_for_keyframe(&mut vrx, &mut erx).await;
                    pipe.stop().await;
                    match res {
                        Ok(keyframe_bytes) => {
                            passed += 1;
                            println!("  PASS: keyframe={keyframe_bytes} bytes");
                            EncoderOutcome::Passed { keyframe_bytes }
                        }
                        Err(reason) => {
                            println!("  FAIL: {} ({reason})", enc.factory_name);
                            failed.push(format!("{} ({reason})", enc.factory_name));
                            EncoderOutcome::Failed(reason)
                        }
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    println!("  SKIP: {} failed to start ({msg})", enc.factory_name);
                    EncoderOutcome::Skipped(msg)
                }
            };
            rows.push((
                enc.factory_name.clone(),
                codec.display_name().to_string(),
                enc.kind.label().to_string(),
                outcome,
            ));
        }
    }

    if let Ok(md_path) = std::env::var("QS_GPU_MATRIX_MD") {
        let mut md = String::from(
            "### Hardware Encoder Matrix\n\n| Encoder | Codec | Backend | Status | Details |\n| --- | --- | --- | --- | --- |\n",
        );
        for (name, codec, backend, outcome) in &rows {
            let (status, details) = match outcome {
                EncoderOutcome::Passed { keyframe_bytes } => {
                    ("PASS", format!("keyframe {keyframe_bytes} bytes"))
                }
                EncoderOutcome::Skipped(r) => ("SKIP", r.replace('|', "\\|")),
                EncoderOutcome::Failed(r) => ("FAIL", r.replace('|', "\\|")),
            };
            let _ = writeln!(
                md,
                "| `{name}` | {codec} | {backend} | **{status}** | {details} |"
            );
        }
        let _ = std::fs::write(&md_path, md);
    }

    println!(
        "Encoder matrix summary: {passed}/{} passed, {} failed",
        rows.len(),
        failed.len()
    );
    assert!(
        failed.is_empty(),
        "started encoder pipelines failed: {failed:?}"
    );
    assert!(
        passed > 0,
        "expected at least one encoder to produce a keyframe"
    );
}
