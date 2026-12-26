#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;

use proptest::prelude::*;
use qs_proto::{ConnectionPath, VideoCodec};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use tracing::Level;

use super::*;
use crate::audio_pw::{AudioNodeKind, AudioSelection, AudioTargetNode};
use crate::config::RateControlMode;
use crate::encoder::{
    BitrateSpec, BitrateUnit, DiscoveredEncoder, EncoderBackendKind, EncoderRegistry, QpProps,
    QpSpec, RateControlStrategy, SpeedPresetKind, SpeedPresetSpec,
};
use crate::server::ViewerPathInfo;

/// Sample session ticket displayed across golden layout tests.
const SAMPLE_TICKET: &str = "qst1_golden_layout_ticket_0123456789";

fn sample_registry() -> EncoderRegistry {
    EncoderRegistry::from_entries(vec![
        DiscoveredEncoder {
            codec: VideoCodec::Av1,
            factory_name: "vaav1enc".into(),
            display_name: "VA-API AV1".into(),
            kind: EncoderBackendKind::VaApi,
            priority: 10,
            rate_control_modes: vec![
                RateControlMode::Cbr,
                RateControlMode::Vbr,
                RateControlMode::Cqp,
                RateControlMode::Qvbr,
            ],
            rc_strategy: RateControlStrategy::EnumProp {
                prop: "rate-control",
                modes: vec![
                    (RateControlMode::Cbr, "cbr".into()),
                    (RateControlMode::Vbr, "vbr".into()),
                    (RateControlMode::Cqp, "cqp".into()),
                    (RateControlMode::Qvbr, "qvbr".into()),
                ],
            },
            rate_control_live: true,
            bitrate_spec: Some(BitrateSpec {
                property: "bitrate",
                unit: BitrateUnit::Kbps,
                signed: false,
                min: 100,
                max: 2_048_000,
                live: true,
            }),
            speed_spec: Some(SpeedPresetSpec {
                property: "target-usage",
                kind: SpeedPresetKind::Numeric,
                min: 1,
                max: 7,
                default_value: 6,
                live: true,
                lower_is_better_quality: true,
            }),
            qp_spec: Some(QpSpec {
                props: QpProps::Single("qp"),
                min: 0,
                max: 255,
                default_value: 128,
                live: true,
            }),
            va_postproc_factory: Some("vapostproc".into()),
            raw_format: "NV12",
        },
        DiscoveredEncoder {
            codec: VideoCodec::H264,
            factory_name: "vah264enc".into(),
            display_name: "VA-API H.264".into(),
            kind: EncoderBackendKind::VaApi,
            priority: 10,
            rate_control_modes: vec![RateControlMode::Cbr, RateControlMode::Vbr],
            rc_strategy: RateControlStrategy::EnumProp {
                prop: "rate-control",
                modes: vec![
                    (RateControlMode::Cbr, "cbr".into()),
                    (RateControlMode::Vbr, "vbr".into()),
                ],
            },
            rate_control_live: true,
            bitrate_spec: Some(BitrateSpec {
                property: "bitrate",
                unit: BitrateUnit::Kbps,
                signed: false,
                min: 100,
                max: 2_048_000,
                live: true,
            }),
            speed_spec: None,
            qp_spec: None,
            va_postproc_factory: Some("vapostproc".into()),
            raw_format: "NV12",
        },
    ])
}

fn sample_app(phase: AppPhase) -> TuiApp {
    let mut app = TuiApp::new(state::TuiInit {
        registry: sample_registry(),
        codec: VideoCodec::Av1,
        encoder_overrides: BTreeMap::new(),
        encoder_profiles: BTreeMap::new(),
        rate_control: RateControlMode::Cbr,
        speed_preset: Some(6),
        qp: Some(128),
        bitrate_kbps: 8_000,
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        audio_selection: AudioSelection::DefaultSinkMonitor,
        audio_label: "Default system output sink".into(),
        audio_bitrate_bps: 128_000,
        ticket: SAMPLE_TICKET.into(),
    });
    app.phase = phase;
    app.telemetry.record_sample(7_800, 128, 60);
    app.viewers.push(ViewerPathInfo {
        id: 1,
        name: Some("Alice".into()),
        path: ConnectionPath::Direct("192.168.1.5:5000".into()),
        supported_video: vec![VideoCodec::Av1, VideoCodec::H264],
        rtt_ms: Some(12),
        loss_permille: 0,
        jitter_ms: 0,
        recv_kbps: 7_750,
        dropped_frames: 0,
        decoded_fps: 60,
    });
    app
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn buffer_text(terminal: &Terminal<TestBackend>, rect: ratatui::layout::Rect) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            if let Some(cell) = buf.cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
    }
    out
}

#[test]
fn golden_layout_renders_setup_starting_live_and_modals_across_sizes() {
    let logs = vec![LogEntry {
        timestamp: "12:00:00".into(),
        level: Level::INFO,
        target: "server".into(),
        message: "Viewer #1 joined".into(),
    }];

    for (w, h) in [(120, 36), (80, 24), (80, 12), (1, 1), (0, 0)] {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        for phase in [AppPhase::Setup, AppPhase::Starting, AppPhase::Live] {
            let mut app = sample_app(phase);
            t.draw(|f| render(f, &mut app, &logs)).unwrap();
        }
        let mut help_app = sample_app(AppPhase::Live);
        help_app.modal = Modal::Help;
        t.draw(|f| render(f, &mut help_app, &logs)).unwrap();
        if w >= 80 && h >= 12 {
            let text = buffer_text(&t, ratatui::layout::Rect::new(0, 0, w, h));
            assert!(text.contains("Press Esc, q, or ? to close"));
        }
    }

    let mut setup = sample_app(AppPhase::Setup);
    let mut term120 = Terminal::new(TestBackend::new(120, 36)).unwrap();
    term120.draw(|f| render(f, &mut setup, &logs)).unwrap();
    let txt = buffer_text(&term120, ratatui::layout::Rect::new(0, 0, 120, 36));
    for landmark in [
        "QuicStreamer Host",
        "STANDBY",
        "Stream Setup",
        "Start Streaming",
        "Viewers",
        "Logs",
        "Copy",
    ] {
        assert!(txt.contains(landmark), "missing {landmark:?} in Setup TUI");
    }
    assert!(!txt.chars().any(char::is_control));

    // Clicking Start Streaming button emits StartStreaming.
    let btn = setup.hitboxes.start_button_rect;
    assert!(!btn.is_empty());
    assert_eq!(
        setup.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: btn.x + 1,
            row: btn.y,
            modifiers: KeyModifiers::NONE,
        }),
        Some(UiCommand::StartStreaming)
    );

    // Live phase shows MUTED badge and locked spec.
    let mut live = sample_app(AppPhase::Live);
    live.audio_muted = true;
    live.telemetry.output_width = Some(1920);
    live.telemetry.output_height = Some(1080);
    term120.draw(|f| render(f, &mut live, &logs)).unwrap();
    let live_txt = buffer_text(&term120, ratatui::layout::Rect::new(0, 0, 120, 36));
    assert!(live_txt.contains("LIVE"));
    assert!(live_txt.contains("MUTED"));
    assert!(live_txt.contains("Out: 1920x1080"));
    assert_eq!(
        live.handle_key(key(KeyCode::Char('m'))),
        Some(UiCommand::ToggleAudioMute)
    );
    assert_eq!(
        live.handle_key(key(KeyCode::Char('f'))),
        Some(UiCommand::ForceKeyframe)
    );
    assert_eq!(
        live.handle_key(key(KeyCode::Char('x'))),
        Some(UiCommand::StopStreaming)
    );
    assert_eq!(
        live.handle_key(key(KeyCode::Esc)),
        Some(UiCommand::StopStreaming)
    );
    assert_eq!(
        live.handle_key(KeyEvent::new_with_kind(
            KeyCode::Char('q'),
            KeyModifiers::NONE,
            ratatui::crossterm::event::KeyEventKind::Release
        )),
        None
    );

    // [TUI-11] Clicking viewers/logs panes focuses them.
    let vp = live.hitboxes.viewers_pane;
    if !vp.is_empty() {
        assert_eq!(
            live.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: vp.x + 1,
                row: vp.y + 1,
                modifiers: KeyModifiers::NONE,
            }),
            None
        );
        assert_eq!(live.focus, FocusPane::Viewers);
    }
    let lp = live.hitboxes.logs_pane;
    if !lp.is_empty() {
        assert_eq!(
            live.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: lp.x + 1,
                row: lp.y + 1,
                modifiers: KeyModifiers::NONE,
            }),
            None
        );
        assert_eq!(live.focus, FocusPane::Logs);
    }

    // [TUI-7] viewer_path_badge covers all 4 ConnectionPath variants exhaustively.
    assert_eq!(
        ui::viewer_path_badge(&ConnectionPath::Direct("a".into())).0,
        "Direct"
    );
    assert_eq!(
        ui::viewer_path_badge(&ConnectionPath::Relay("b".into())).0,
        "Relay"
    );
    assert_eq!(
        ui::viewer_path_badge(&ConnectionPath::Custom("c".into())).0,
        "Custom"
    );
    assert_eq!(ui::viewer_path_badge(&ConnectionPath::Unknown).0, "?");

    // [TUI-3] TuiInit Debug redacts ticket.
    let init_dbg = format!(
        "{:?}",
        state::TuiInit {
            registry: sample_registry(),
            codec: VideoCodec::Av1,
            encoder_overrides: BTreeMap::new(),
            encoder_profiles: BTreeMap::new(),
            rate_control: RateControlMode::Cbr,
            speed_preset: None,
            qp: None,
            bitrate_kbps: 8_000,
            max_width: 1920,
            max_height: 1080,
            fps: 60,
            audio_selection: AudioSelection::Disabled,
            audio_label: "Off".into(),
            audio_bitrate_bps: 128_000,
            ticket: SAMPLE_TICKET.into(),
        }
    );
    assert!(init_dbg.contains("[REDACTED]"));
    assert!(!init_dbg.contains(SAMPLE_TICKET));
}

#[test]
fn setup_codec_switch_preserves_per_encoder_profile_and_rejects_unavailable() {
    let mut app = sample_app(AppPhase::Setup);
    app.select_rate_control(RateControlMode::Cqp);
    app.qp = Some(111);
    app.save_active_profile();

    // Unavailable codec (VP9) shows toast and keeps AV1 active.
    app.select_codec(VideoCodec::Vp9);
    assert_eq!(app.codec, VideoCodec::Av1);
    assert!(app.active_toast().is_some());

    // Switch to H.264 (no CQP/QP spec) -> falls back cleanly without leaking 111.
    app.select_codec(VideoCodec::H264);
    assert_eq!(app.codec, VideoCodec::H264);
    assert_eq!(app.qp, None);

    // [TUI-6] Opening/committing QP modal when active encoder has qp_spec == None is rejected.
    app.open_numeric_modal(InputTarget::Qp);
    assert!(matches!(app.modal, Modal::None));
    assert_eq!(app.qp, None);
    app.commit_numeric_input_for_test(InputTarget::Qp, "22");
    assert_eq!(app.qp, None);

    // Switch back to AV1 -> restores saved CQP/111.
    app.select_codec(VideoCodec::Av1);
    assert_eq!(app.rate_control, RateControlMode::Cqp);
    assert_eq!(app.qp, Some(111));
}

#[test]
fn parsers_validate_bounds_and_audio_picker_handles_refresh() {
    assert_eq!(parse_bitrate_kbps("12000"), Ok(12_000));
    assert_eq!(parse_bitrate_kbps("12M"), Ok(12_000));
    assert_eq!(parse_bitrate_kbps("12.5mbps"), Ok(12_500));
    assert_eq!(parse_bitrate_kbps("500k"), Ok(500));
    assert!(parse_bitrate_kbps("50").is_err());
    assert!(parse_bitrate_kbps("abc").is_err());

    assert_eq!(parse_audio_bitrate_kbps("128"), Ok(128));
    assert_eq!(parse_audio_bitrate_kbps("128k"), Ok(128));
    assert!(parse_audio_bitrate_kbps("3").is_err());
    assert!(parse_audio_bitrate_kbps("651").is_err());

    assert_eq!(parse_resolution("2560x1440"), Ok((2560, 1440)));
    assert!(parse_resolution("100x100").is_err());
    assert_eq!(parse_fps("60"), Ok(60));
    assert!(parse_fps("0").is_err());
    assert_eq!(parse_qp("25", 0, 51), Ok(25));
    assert!(parse_qp("52", 0, 51).is_err());

    let mut app = sample_app(AppPhase::Setup);
    let n1 = AudioTargetNode {
        id: 10,
        serial: Some(100),
        kind: AudioNodeKind::App,
        name: "game".into(),
        display_name: "Game".into(),
        binary: None,
    };
    app.open_audio_picker_loading();
    assert!(app.handle_key(key(KeyCode::Enter)).is_none());
    app.update_audio_picker_nodes(vec![n1]);
    assert_eq!(
        app.handle_key(key(KeyCode::Enter)),
        Some(UiCommand::ApplyAudioSelection(
            AudioSelection::DefaultSinkMonitor
        ))
    );

    // [TUI-4] Scrolling AudioPicker keeps cursor and last node visible on 80x24 and 80x12.
    let many_nodes: Vec<AudioTargetNode> = (0..20u32)
        .map(|i| AudioTargetNode {
            id: 100 + i,
            serial: Some(u64::from(200 + i)),
            kind: AudioNodeKind::App,
            name: format!("app_{i}"),
            display_name: format!("AudioApp-{i:02}"),
            binary: None,
        })
        .collect();
    app.open_audio_picker_loading();
    app.update_audio_picker_nodes(many_nodes.clone());
    for _ in 0..25 {
        app.handle_key(key(KeyCode::Down));
    }
    for (w, h) in [(80, 24), (80, 12)] {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| render(f, &mut app, &[])).unwrap();
        let txt = buffer_text(&t, ratatui::layout::Rect::new(0, 0, w, h));
        assert!(txt.contains("▸"), "missing cursor marker on {w}x{h}");
        assert!(txt.contains("AudioApp-19"), "last node clipped on {w}x{h}");
    }

    // [TUI-5] Selecting target, toggling off or disappearing on refresh fails safe to Disabled (NOT DefaultSink).
    app.handle_key(key(KeyCode::Char(' '))); // Select AudioApp-19
    app.handle_key(key(KeyCode::Char(' '))); // Toggle off last target -> Disabled
    assert!(matches!(
        app.modal,
        Modal::AudioPicker {
            selection: state::AudioPickerSelection::Disabled,
            ..
        }
    ));
    app.handle_key(key(KeyCode::Char(' '))); // Re-select AudioApp-19
    app.update_audio_picker_nodes(vec![]); // Node vanishes on refresh -> Disabled + Warn toast
    assert!(matches!(
        app.modal,
        Modal::AudioPicker {
            selection: state::AudioPickerSelection::Disabled,
            ..
        }
    ));
    assert_eq!(app.active_toast().unwrap().kind, ToastKind::Warn);

    // [TUI-8/TUI-5] NumericInput ignores control and bidi override chars on input.
    app.modal = Modal::None;
    app.open_numeric_modal(InputTarget::Bitrate);
    app.handle_key(key(KeyCode::Char('\x07')));
    app.handle_key(key(KeyCode::Char('\u{202E}')));
    app.handle_key(key(KeyCode::Char('\u{2066}')));
    if let Modal::NumericInput { ref buf, .. } = app.modal {
        assert!(!buf.chars().any(char::is_control));
        assert!(!buf.contains('\u{202E}'));
        assert!(!buf.contains('\u{2066}'));
    } else {
        panic!("expected NumericInput modal");
    }

    // [TUI-4] Partial audio target disappearance warns and keeps surviving target.
    app.modal = Modal::None;
    app.open_audio_picker_loading();
    let node_a = AudioTargetNode {
        id: 1,
        serial: Some(101),
        kind: AudioNodeKind::App,
        name: "app_a".into(),
        display_name: "App A".into(),
        binary: None,
    };
    let node_b = AudioTargetNode {
        id: 2,
        serial: Some(102),
        kind: AudioNodeKind::App,
        name: "app_b".into(),
        display_name: "App B".into(),
        binary: None,
    };
    let key_a = node_a.pipewire_target();
    let key_b = node_b.pipewire_target();
    app.update_audio_picker_nodes(vec![node_a, node_b.clone()]);
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Char(' '))); // Select AppA
    app.handle_key(key(KeyCode::Down));
    app.handle_key(key(KeyCode::Char(' '))); // Select AppB
    app.update_audio_picker_nodes(vec![node_b]); // AppA vanishes, AppB remains
    match &app.modal {
        Modal::AudioPicker {
            selection: state::AudioPickerSelection::Targets(t),
            ..
        } => {
            assert!(!t.contains(&key_a));
            assert!(t.contains(&key_b));
        }
        other => panic!("expected surviving AppB target, got {other:?}"),
    }
    assert_eq!(app.active_toast().unwrap().kind, ToastKind::Warn);

    // [TUI-3] Unsupported qp/speed cleared when loading profile onto encoder without specs,
    // and out-of-range stepping clamps before stepping.
    let mut no_spec_enc = sample_registry()
        .resolve(VideoCodec::Av1, None)
        .unwrap()
        .clone();
    no_spec_enc.qp_spec = None;
    no_spec_enc.speed_spec = None;
    let no_spec_factory = no_spec_enc.factory_name.clone();
    let mut no_spec_app = TuiApp::new(state::TuiInit {
        registry: EncoderRegistry::from_entries(vec![no_spec_enc]),
        codec: VideoCodec::Av1,
        encoder_overrides: BTreeMap::new(),
        encoder_profiles: BTreeMap::new(),
        rate_control: RateControlMode::Cbr,
        speed_preset: Some(5),
        qp: Some(28),
        bitrate_kbps: 8_000,
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        audio_selection: AudioSelection::DefaultSinkMonitor,
        audio_label: "Default system output sink".into(),
        audio_bitrate_bps: 128_000,
        ticket: SAMPLE_TICKET.into(),
    });
    assert_eq!(no_spec_app.qp, None);
    assert_eq!(no_spec_app.speed_preset, None);
    no_spec_app.encoder_profiles.insert(
        no_spec_factory,
        crate::config::EncoderProfile {
            rate_control: None,
            qp: Some(28),
            speed_preset: Some(5),
        },
    );
    no_spec_app.load_active_profile();
    assert_eq!(no_spec_app.qp, None);
    assert_eq!(no_spec_app.speed_preset, None);

    let mut range_app = sample_app(AppPhase::Setup);
    if let Some(spec) = range_app
        .active_encoder_info()
        .and_then(|e| e.qp_spec.as_ref())
    {
        let max = spec.max;
        range_app.qp = Some(max.saturating_add(500));
        range_app.step_qp(false);
        assert!(range_app.qp.unwrap() <= max);
    }
    if let Some(spec) = range_app
        .active_encoder_info()
        .and_then(|e| e.speed_spec.as_ref())
    {
        let max = spec.max;
        range_app.speed_preset = Some(max.saturating_add(500));
        range_app.step_speed(false);
        assert!(range_app.speed_preset.unwrap() <= max);
    }
    // [TUI-12] Starting phase key handling.
    app.modal = Modal::None;
    app.phase = AppPhase::Starting;
    assert_eq!(
        app.handle_key(key(KeyCode::Esc)),
        Some(UiCommand::CancelStarting)
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Char('c'))),
        Some(UiCommand::CopyTicket)
    );
    assert_eq!(
        app.handle_key(key(KeyCode::Char('q'))),
        Some(UiCommand::Quit)
    );
}

#[test]
fn sanitize_terminal_text_strips_escape_sequences_and_log_buffer_recovers_poison() {
    let dirty = "hello\x1b[2J\x1b]52;c;abcd\x07\x1b(B\r\n\u{009B}31m\u{009D}0;t\u{009C}\u{0090}dcs\u{009C}\u{202E}rtl\u{2066}iso\u{2069}world";
    let clean = sanitize_terminal_text(dirty);
    assert!(!clean.chars().any(char::is_control));
    assert!(!clean.contains('\u{202E}'));
    assert!(!clean.contains('\u{2066}'));
    assert!(!clean.contains("dcs"));
    assert_eq!(clean, "hello   rtl iso world");

    let buf = LogBuffer::new();
    buf.poison_for_test();
    buf.push(LogEntry {
        timestamp: "00:00:00".into(),
        level: Level::INFO,
        target: "t".into(),
        message: "recovered".into(),
    });
    assert_eq!(buf.len(), 1);
}

fn adversarial_terminal_string() -> impl Strategy<Value = String> {
    let chunk = prop_oneof![
        3 => any::<char>().prop_map(|c| c.to_string()),
        1 => Just("\x1b[31m".to_string()),
        1 => Just("\x1b]52;c;abcd\x07".to_string()),
        1 => Just("\u{009B}2J".to_string()),
        1 => Just("\u{0090}dcs\u{009C}".to_string()),
        1 => Just("\u{009D}0;title\u{009C}".to_string()),
        1 => Just("\u{061C}\u{200E}\u{202E}\u{2066}\u{2069}".to_string()),
        1 => Just("\x18\x1a\x07\r\n".to_string()),
    ];
    proptest::collection::vec(chunk, 0..32).prop_map(|parts| parts.concat())
}

proptest! {
    #[test]
    fn sanitize_terminal_text_never_emits_control_chars(s in adversarial_terminal_string()) {
        let cleaned = sanitize_terminal_text(&s);
        prop_assert!(!cleaned.chars().any(char::is_control));
        let has_bidi = cleaned.chars().any(super::log_layer::is_bidi_control);
        prop_assert!(!has_bidi);
    }

    #[test]
    fn parse_bitrate_kbps_matches_bounds_and_units(kbps in 0u32..=2_200_000) {
        let expected_ok = (crate::config::MIN_VIDEO_BITRATE_KBPS..=crate::config::MAX_VIDEO_BITRATE_KBPS).contains(&kbps);
        prop_assert_eq!(parse_bitrate_kbps(&format!("{kbps}k")).is_ok(), expected_ok);
        prop_assert_eq!(parse_bitrate_kbps(&format!("{kbps} kbps")).is_ok(), expected_ok);
        let mbps_str = format!("{:.3}m", f64::from(kbps) / 1000.0);
        prop_assert_eq!(parse_bitrate_kbps(&mbps_str).is_ok(), expected_ok);
    }

    #[test]
    fn parse_fps_matches_exact_bounds(v in any::<u32>()) {
        let expected_ok = (crate::config::MIN_FPS..=crate::config::MAX_FPS).contains(&v);
        prop_assert_eq!(parse_fps(&v.to_string()).is_ok(), expected_ok);
    }

    #[test]
    fn parse_audio_bitrate_matches_exact_bounds(v in any::<u32>()) {
        let expected_ok = (crate::tui::state::OPUS_MIN_KBPS..=crate::tui::state::OPUS_MAX_KBPS).contains(&v);
        prop_assert_eq!(parse_audio_bitrate_kbps(&v.to_string()).is_ok(), expected_ok);
    }

    #[test]
    fn parse_qp_matches_exact_bounds(v in any::<u32>(), lo in 0u32..50, span in 0u32..200) {
        let hi = lo + span;
        prop_assert_eq!(parse_qp(&v.to_string(), lo, hi).is_ok(), (lo..=hi).contains(&v));
    }

    #[test]
    fn parse_resolution_matches_exact_bounds(w in 0u32..9000, h in 0u32..5000) {
        let expected_ok = (crate::config::MIN_DIM..=crate::config::MAX_AV1_WIDTH).contains(&w)
            && (crate::config::MIN_DIM..=crate::config::MAX_AV1_HEIGHT).contains(&h);
        prop_assert_eq!(parse_resolution(&format!("{w}x{h}")).is_ok(), expected_ok);
    }
}
