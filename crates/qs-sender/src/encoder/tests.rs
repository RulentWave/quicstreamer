#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use super::*;

fn mk_enc(codec: VideoCodec, name: &str, priority: u32) -> DiscoveredEncoder {
    DiscoveredEncoder {
        codec,
        factory_name: name.into(),
        display_name: name.into(),
        kind: EncoderBackendKind::Software,
        priority,
        rate_control_modes: vec![RateControlMode::Cbr],
        rc_strategy: RateControlStrategy::Fixed,
        rate_control_live: false,
        bitrate_spec: None,
        speed_spec: None,
        qp_spec: None,
        va_postproc_factory: None,
        raw_format: "I420",
    }
}

#[test]
fn classifies_va_vulkan_nvenc_and_software_factories() {
    assert_eq!(
        classify_factory("vaav1enc"),
        Some((VideoCodec::Av1, EncoderBackendKind::VaApi, 10))
    );
    assert_eq!(
        classify_factory("varenderD129h265enc"),
        Some((VideoCodec::H265, EncoderBackendKind::VaApi, 40))
    );
    assert_eq!(
        classify_factory("vulkanh264device1enc"),
        Some((VideoCodec::H264, EncoderBackendKind::Vulkan, 35))
    );
    assert_eq!(
        classify_factory("svtav1enc"),
        Some((VideoCodec::Av1, EncoderBackendKind::Software, 60))
    );
    assert_eq!(
        classify_factory("vp9enc"),
        Some((VideoCodec::Vp9, EncoderBackendKind::Software, 60))
    );
    assert_eq!(classify_factory("opusenc"), None);
    assert_eq!(classify_factory("varenderDav1enc"), None);
    assert_eq!(classify_factory("vulkanh264deviceenc"), None);
    assert_eq!(classify_factory("vulkanh264deviceXenc"), None);
}

#[test]
fn registry_sorts_resolves_and_strategy_never_emits_unverified_nicks() {
    let reg = EncoderRegistry::from_entries(vec![
        mk_enc(VideoCodec::Av1, "svtav1enc", 60),
        mk_enc(VideoCodec::Av1, "vaav1enc", 10),
        mk_enc(VideoCodec::Vp9, "vp9enc", 60),
    ]);
    assert_eq!(
        reg.supported_codecs(),
        vec![VideoCodec::Av1, VideoCodec::Vp9]
    );
    assert_eq!(
        reg.resolve(VideoCodec::Av1, None).unwrap().factory_name,
        "vaav1enc"
    );
    assert_eq!(
        reg.resolve(VideoCodec::Av1, Some("svtav1enc"))
            .unwrap()
            .factory_name,
        "svtav1enc"
    );
    assert_eq!(
        reg.resolve(VideoCodec::Av1, Some("nonexistent"))
            .unwrap()
            .factory_name,
        "vaav1enc"
    );
    assert!(reg.find_factory("vp9enc").is_some());
    assert!(reg.find_factory("missing").is_none());

    let strat = RateControlStrategy::Fixed;
    assert_eq!(strat.supported_modes(), vec![RateControlMode::Cbr]);
    assert_eq!(strat.enum_nick_for(RateControlMode::Cbr), None);
    let e = RateControlStrategy::EnumProp {
        prop: "rate-control",
        modes: vec![(RateControlMode::Vbr, "vbr".into())],
    };
    assert_eq!(e.enum_nick_for(RateControlMode::Cbr), None);
    assert_eq!(
        e.enum_nick_for(RateControlMode::Vbr),
        Some(("rate-control", "vbr"))
    );

    let svt = RateControlStrategy::SvtAv1;
    assert_eq!(
        svt.supported_modes(),
        vec![
            RateControlMode::Vbr,
            RateControlMode::Cqp,
            RateControlMode::Qvbr,
        ]
    );
    assert_eq!(svt.enum_nick_for(RateControlMode::Cbr), None);
    let x264 = RateControlStrategy::X264Pass {
        modes: vec![
            (RateControlMode::Cbr, "cbr".into()),
            (RateControlMode::Cqp, "quant".into()),
        ],
    };
    assert_eq!(
        x264.supported_modes(),
        vec![RateControlMode::Cbr, RateControlMode::Cqp]
    );
    assert_eq!(
        x264.enum_nick_for(RateControlMode::Cqp),
        Some(("pass", "quant"))
    );
    assert_eq!(
        x264.enum_nick_for(RateControlMode::Cbr),
        Some(("pass", "cbr"))
    );

    // effective_rate_control falls back to first supported mode when requested mode is absent.
    let mut enc = mk_enc(VideoCodec::H264, "testenc", 50);
    enc.rate_control_modes = vec![RateControlMode::Vbr, RateControlMode::Cqp];
    enc.rc_strategy = RateControlStrategy::EnumProp {
        prop: "rate-control",
        modes: vec![
            (RateControlMode::Vbr, "vbr".into()),
            (RateControlMode::Cqp, "cqp".into()),
        ],
    };
    assert_eq!(
        enc.effective_rate_control(RateControlMode::Cbr),
        RateControlMode::Vbr
    );
    assert_eq!(
        enc.effective_rate_control(RateControlMode::Cqp),
        RateControlMode::Cqp
    );
}

#[test]
fn backend_kind_labels_and_hw_flags_exhaustive() {
    for (kind, label, is_hw) in [
        (EncoderBackendKind::VaApi, "VA-API", true),
        (EncoderBackendKind::Nvenc, "NVENC", true),
        (EncoderBackendKind::Vulkan, "Vulkan", true),
        (EncoderBackendKind::Software, "CPU", false),
    ] {
        assert_eq!(kind.label(), label);
        assert_eq!(kind.is_hardware(), is_hw);
    }
}

#[test]
fn clamped_qp_range_guarantees_min_le_max_even_at_zero_max() {
    for (raw_min, max, expected_min, expected_def) in [
        (0u32, 0u32, 0u32, 0u32),
        (0, 1, 1, 1),
        (0, 63, 1, 35),
        (5, 3, 3, 3),
        (10, 51, 10, 35),
    ] {
        let (min, got_max, def) = clamp_qp_range(raw_min, max, 35);
        assert_eq!((min, got_max, def), (expected_min, max, expected_def));
    }
}
