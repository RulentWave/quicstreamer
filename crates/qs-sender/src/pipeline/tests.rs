#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::*;

/// Baseline video bitrate (kbps) used across pipeline unit tests.
const SAMPLE_BITRATE_KBPS: u32 = 6_000;
/// Baseline frame rate used across synthetic hardware tests.
const SAMPLE_FPS: u32 = 30;
/// Baseline synthetic resolution.
const SAMPLE_W: u32 = 640;
const SAMPLE_H: u32 = 360;

#[test]
fn compute_key_int_max_and_dim_clamping_boundaries() {
    assert_eq!(compute_key_int_max(1), 30);
    assert_eq!(compute_key_int_max(6), 30);
    assert_eq!(compute_key_int_max(60), 300);
    assert_eq!(compute_key_int_max(240), 1024);
    assert_eq!(compute_key_int_max(u32::MAX), 1024);

    assert_eq!(encoder_min_dims(VideoCodec::H265), (130, 128));
    assert_eq!(encoder_min_dims(VideoCodec::H264), (128, 128));
    assert_eq!(
        encoder_max_dims(VideoCodec::Av1),
        (MAX_AV1_WIDTH, MAX_AV1_HEIGHT)
    );
    assert_eq!(
        encoder_max_dims(VideoCodec::H264),
        (MAX_H264_DIM, MAX_H264_DIM)
    );

    assert_eq!(
        clamp_even_dims(127, 127, (130, 128), (1920, 1080)),
        (130, 128)
    );
    assert_eq!(
        clamp_even_dims(641, 361, (128, 128), (1920, 1080)),
        (640, 360)
    );
    assert_eq!(fit_even_dimensions(None, Some(1080), 1920, 1080), None);
    assert_eq!(fit_even_dimensions(Some(1920), None, 1920, 1080), None);
    assert_eq!(fit_even_dimensions(Some(0), Some(1080), 1920, 1080), None);
    assert_eq!(fit_even_dimensions(Some(1920), Some(0), 1920, 1080), None);
    // Width-limiting scaling branch (mw * sh <= mh * sw).
    assert_eq!(
        fit_even_dimensions(Some(2000), Some(1000), 1000, 1000),
        Some((1000, 500))
    );
    assert_eq!(
        fit_even_dimensions(Some(3840), Some(2160), 1920, 1080),
        Some((1920, 1080))
    );
    assert_eq!(
        fit_even_dimensions(Some(1280), Some(720), 1920, 1080),
        Some((1280, 720))
    );
    assert_eq!(
        fit_even_dimensions(Some(1000), Some(2000), 1000, 1000),
        Some((500, 1000))
    );
}

#[test]
fn monotonic_pts_tracker_never_goes_backward() {
    let tracker = MonotonicPtsTracker::new();
    assert_eq!(tracker.last_emitted_pts_us(), None);
    assert_eq!(tracker.map_pts(100), 100);
    assert_eq!(tracker.map_pts(200), 200);
    // Equal or smaller raw PTS advances strictly by 1.
    assert_eq!(tracker.map_pts(200), 201);
    assert_eq!(tracker.map_pts(0), 202);
    assert_eq!(tracker.last_emitted_pts_us(), Some(202));
}

#[test]
fn svtav1_rate_props_and_bitrate_unit_conversion() {
    let cbr = compute_svtav1_rate_props(RateControlMode::Cbr, 8_000, 30);
    assert_eq!(cbr.target_bitrate, 8_000);
    assert_eq!(cbr.max_bitrate, 0);
    assert_eq!(cbr.crf, -1);

    let vbr = compute_svtav1_rate_props(RateControlMode::Vbr, 8_000, 30);
    assert_eq!(vbr.target_bitrate, 8_000);
    assert_eq!(vbr.max_bitrate, 0);
    assert_eq!(vbr.crf, -1);

    let cqp = compute_svtav1_rate_props(RateControlMode::Cqp, 8_000, 0);
    assert_eq!(cqp.target_bitrate, 0);
    assert_eq!(cqp.crf, 1);

    let qvbr = compute_svtav1_rate_props(RateControlMode::Qvbr, 200_000, 99);
    assert_eq!(qvbr.max_bitrate, 100_000);
    assert_eq!(qvbr.crf, 63);

    let bps_spec = BitrateSpec {
        property: "target-bitrate",
        unit: BitrateUnit::Bps,
        signed: true,
        min: 100_000,
        max: 50_000_000,
        live: true,
    };
    assert_eq!(compute_bitrate_value(&bps_spec, 6_000), 6_000_000);
    assert_eq!(compute_bitrate_value(&bps_spec, 99_999), 50_000_000);
    assert_eq!(compute_bitrate_value(&bps_spec, 1), 100_000);

    // Signed i32::MAX cap and unsigned Kbps conversion.
    let big_signed = BitrateSpec {
        property: "target-bitrate",
        unit: BitrateUnit::Bps,
        signed: true,
        min: 0,
        max: u32::MAX,
        live: true,
    };
    assert_eq!(
        compute_bitrate_value(&big_signed, 3_000_000),
        u64::try_from(i32::MAX).unwrap()
    );
    let kbps_unsigned = BitrateSpec {
        property: "bitrate",
        unit: BitrateUnit::Kbps,
        signed: false,
        min: 500,
        max: 100_000,
        live: false,
    };
    assert_eq!(compute_bitrate_value(&kbps_unsigned, 6_000), 6_000);
    assert_eq!(compute_bitrate_value(&kbps_unsigned, 10), 500);
    assert_eq!(compute_bitrate_value(&kbps_unsigned, 200_000), 100_000);

    let enum_speed = SpeedPresetSpec {
        property: "speed-preset",
        kind: SpeedPresetKind::Enum(vec![(1, "ultrafast".into()), (5, "medium".into())]),
        min: 1,
        max: 5,
        default_value: 1,
        live: false,
        lower_is_better_quality: false,
    };
    assert_eq!(resolve_speed_enum_nick(&enum_speed, 0), Some("ultrafast"));
    assert_eq!(resolve_speed_enum_nick(&enum_speed, 5), Some("medium"));
    assert_eq!(resolve_speed_enum_nick(&enum_speed, 99), Some("medium"));
    let num_speed = SpeedPresetSpec {
        kind: SpeedPresetKind::Numeric,
        ..enum_speed
    };
    assert_eq!(resolve_speed_enum_nick(&num_speed, 3), None);
}

#[test]
fn video_frame_forwarder_gates_deltas_on_overflow_and_recovers_on_keyframe() {
    let (tx, mut rx) = mpsc::channel(2);
    let notify = Arc::new(Notify::new());
    let fwd = VideoFrameForwarder::new(tx, Arc::clone(&notify));
    let mk = |is_key, pts| EncodedVideoFrame {
        codec: VideoCodec::H264,
        session_epoch: SessionEpoch(1),
        is_keyframe: is_key,
        pts_us: pts,
        width: SAMPLE_W,
        height: SAMPLE_H,
        codec_string: "avc1.640028".into(),
        data: Bytes::from_static(b"frame"),
    };

    assert!(fwd.forward(mk(true, 1)));
    assert!(fwd.forward(mk(false, 2)));
    // Channel capacity 2 is full -> overflow sets needs_keyframe and notifies PLI.
    let pli_wait = notify.notified();
    tokio::pin!(pli_wait);
    assert!(fwd.forward(mk(false, 3)));
    assert!(fwd.needs_keyframe());
    let waker_rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    waker_rt
        .block_on(async { tokio::time::timeout(Duration::from_millis(50), &mut pli_wait).await })
        .unwrap();

    // Keyframe hitting a full channel also keeps needs_keyframe set and wakes PLI.
    assert!(fwd.forward(mk(true, 31)));
    assert!(fwd.needs_keyframe());

    // Drain stale frames BEFORE a fresh keyframe arrives.
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_ok());

    // Delta while needs_keyframe is set must be gated.
    assert!(fwd.forward(mk(false, 4)));
    assert!(rx.try_recv().is_err());

    // Keyframe clears needs_keyframe and flows through.
    assert!(fwd.forward(mk(true, 5)));
    assert!(!fwd.needs_keyframe());
    assert_eq!(rx.try_recv().unwrap().pts_us, 5);

    // Closed receiver returns false cleanly.
    drop(rx);
    assert!(!fwd.forward(mk(true, 6)));
}

#[tokio::test]
async fn hardware_linear_video_pipeline_emits_keyframe_and_recovers_overflow() {
    let registry = EncoderRegistry::discover().unwrap();
    let Some(codec) = registry.supported_codecs().into_iter().next() else {
        return;
    };
    let (vtx, mut vrx) = mpsc::channel(2);
    let (etx, mut erx) = mpsc::channel(8);
    let pli = Arc::new(Notify::new());
    let params = VideoParams {
        codec,
        session_epoch: SessionEpoch(1),
        src_width: Some(SAMPLE_W),
        src_height: Some(SAMPLE_H),
        max_width: SAMPLE_W,
        max_height: SAMPLE_H,
        fps: SAMPLE_FPS,
        bitrate_kbps: SAMPLE_BITRATE_KBPS,
        encoder_factory: None,
        rate_control: RateControlMode::Cbr,
        qp: None,
        speed_preset: None,
    };
    let pipe = VideoPipeline::start(
        VideoCaptureSource::Synthetic {
            width: SAMPLE_W,
            height: SAMPLE_H,
            source_fps: SAMPLE_FPS,
        },
        &params,
        vtx,
        pli,
        etx,
    )
    .unwrap();

    let first = tokio::select! {
        ev = erx.recv() => panic!("unexpected video pipeline event before first frame: {ev:?}"),
        res = tokio::time::timeout(Duration::from_secs(10), vrx.recv()) => {
            res.expect("timed out waiting for first encoded frame")
                .expect("video channel closed")
        }
    };
    assert_eq!(first.codec, codec);
    assert_eq!(first.session_epoch, SessionEpoch(1));
    assert!(first.is_keyframe);
    assert!(!first.data.is_empty());

    // Wait for real bounded-channel overflow (cap=2) to trigger needs_keyframe, then drain & recover.
    let overflow_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < overflow_deadline && !pipe.needs_keyframe() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pipe.needs_keyframe(), "expected bounded channel overflow");
    while vrx.try_recv().is_ok() {}
    assert!(
        pipe.force_keyframe(),
        "expected upstream force_keyframe event to be accepted"
    );
    let mut got_key = false;
    for _ in 0..30 {
        if let Ok(Some(f)) = tokio::time::timeout(Duration::from_secs(2), vrx.recv()).await
            && f.is_keyframe
        {
            got_key = true;
            break;
        }
    }
    assert!(got_key, "expected keyframe after force_keyframe()");
    assert!(!pipe.needs_keyframe(), "keyframe must clear overflow gate");
    pipe.stop().await;
}

#[tokio::test]
async fn opusenc_synthetic_audio_pipeline_emits_frames() {
    gst::init().unwrap();
    if gst::ElementFactory::find("opusenc").is_none() {
        return;
    }
    let (atx, mut arx) = mpsc::channel(16);
    let (etx, mut erx) = mpsc::channel(8);
    let pipe =
        AudioPipeline::synthetic(128_000, OpusFrameMs::Ms20, SessionEpoch(2), atx, etx).unwrap();
    let frame = tokio::select! {
        ev = erx.recv() => panic!("unexpected audio pipeline event before frame: {ev:?}"),
        res = tokio::time::timeout(Duration::from_secs(5), arx.recv()) => {
            res.expect("timed out waiting for Opus frame")
                .expect("audio channel closed")
        }
    };
    assert_eq!(frame.session_epoch, SessionEpoch(2));
    assert!(!frame.data.is_empty());
    pipe.stop().await;
}

#[test]
fn raw_video_caps_2x2_matrix_and_checked_prop_helpers() {
    gst::init().unwrap();
    for (va, src, expect_va_first, expect_fps) in [
        (VaPostproc::Present, CaptureSourceKind::Live, true, false),
        (VaPostproc::Absent, CaptureSourceKind::Live, false, false),
        (
            VaPostproc::Present,
            CaptureSourceKind::Synthetic,
            false,
            true,
        ),
        (
            VaPostproc::Absent,
            CaptureSourceKind::Synthetic,
            false,
            true,
        ),
    ] {
        let caps = build_raw_video_caps_for_format(
            Some((1280, 720)),
            (64, 64),
            (1920, 1080),
            60,
            "NV12",
            va,
            src,
        )
        .unwrap();
        let first_features = caps.features(0).unwrap();
        assert_eq!(first_features.contains("memory:VAMemory"), expect_va_first);
        let first_struct = caps.structure(0).unwrap();
        assert_eq!(first_struct.has_field("framerate"), expect_fps);
    }

    // Checked property helpers never panic on missing props, type mismatch, negative UInt, or bad enum/flags nick.
    let sink = gst::ElementFactory::make("fakesink").build().unwrap();
    set_i32_prop_clamped(&sink, "nonexistent-prop", -1);
    set_i32_prop_clamped(&sink, "num-buffers", -1); // ParamSpecInt -> clamped safely
    assert_eq!(sink.property::<i32>("num-buffers"), -1);
    set_i32_prop_clamped(&sink, "last-sample", 0); // type mismatch -> no-op
    // Real ParamSpecUInt: negative value must be ignored (never clamped to 0).
    let queue = gst::ElementFactory::make("queue").build().unwrap();
    queue.set_property("max-size-buffers", 7u32);
    set_i32_prop_clamped(&queue, "max-size-buffers", -1);
    assert_eq!(queue.property::<u32>("max-size-buffers"), 7u32);
    // `videotestsrc`: verify valid enum nick applies, invalid nick is ignored.
    if let Ok(vts) = gst::ElementFactory::make("videotestsrc").build() {
        set_enum_or_flags_nick_checked(&vts, "pattern", "snow");
        assert_eq!(
            vts.property_value("pattern").serialize().unwrap().as_str(),
            "snow"
        );
        set_enum_or_flags_nick_checked(&vts, "pattern", "definitely-not-a-nick");
        assert_eq!(
            vts.property_value("pattern").serialize().unwrap().as_str(),
            "snow"
        );
        set_enum_or_flags_nick_checked(&vts, "pattern", "smpte");
        assert_eq!(
            vts.property_value("pattern").serialize().unwrap().as_str(),
            "smpte"
        );
        set_enum_or_flags_nick_checked(&vts, "num-buffers", "bad"); // non-enum/flags prop -> no-op
        set_i32_prop_clamped(&vts, "animation-mode", -1); // non-int prop -> no-op
    }
    // Verify GFlags nick checking when x264enc is installed.
    if let Ok(x264) = gst::ElementFactory::make("x264enc").build() {
        set_enum_or_flags_nick_checked(&x264, "tune", "zerolatency");
        let serialized = x264.property_value("tune").serialize().unwrap();
        assert!(serialized.contains("zerolatency"), "got {serialized}");
    }

    // AudioPipeline::from_pipewire rejects Disabled and empty Targets.
    let (atx, _arx) = mpsc::channel(4);
    let (etx, _erx) = mpsc::channel(4);
    assert!(matches!(
        AudioPipeline::from_pipewire(
            "qs-test-node",
            &AudioSelection::Disabled,
            128_000,
            OpusFrameMs::Ms20,
            SessionEpoch(1),
            etx.clone(),
            atx.clone(),
        ),
        Err(PipelineError::InvalidConfig(_))
    ));
    assert!(matches!(
        AudioPipeline::from_pipewire(
            "qs-test-node",
            &AudioSelection::Targets(Vec::new()),
            128_000,
            OpusFrameMs::Ms20,
            SessionEpoch(1),
            etx,
            atx,
        ),
        Err(PipelineError::InvalidConfig(_))
    ));
}
