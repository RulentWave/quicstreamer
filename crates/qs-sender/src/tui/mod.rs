pub mod log_layer;
pub mod state;
pub mod terminal;
pub mod ui;

pub use log_layer::{LogBuffer, LogEntry, sanitize_terminal_text};
pub use state::{
    AppPhase, AudioPickerSelection, ControlRow, FocusPane, InputTarget, Modal, OPUS_MAX_KBPS,
    OPUS_MIN_KBPS, ToastKind, TuiApp, UiCommand, parse_audio_bitrate_kbps, parse_bitrate_kbps,
    parse_resolution,
};
pub use terminal::TerminalGuard;
pub use ui::render;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use qs_proto::{BitrateMode, ConnectionPath, VideoCodec};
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
        let mut app = TuiApp::new(
            phase,
            sample_registry(),
            VideoCodec::Av1,
            BTreeMap::new(),
            RateControlMode::Cbr,
            Some(6),
            Some(128),
            BitrateMode::Abr,
            6_000,
            6_000,
            1_500,
            14_000,
            1920,
            1080,
            60,
            "Default system output sink".into(),
            128_000,
            false,
        );
        app.ticket = "qst1_exampleticketvalue1234567890".into();
        app.telemetry.record_sample(5_800, 128, 60);
        app.viewers.push(ViewerPathInfo {
            id: 1,
            name: Some("Alice".into()),
            path: ConnectionPath::Direct("192.168.1.5:5000".into()),
            supported_video: vec![VideoCodec::H264],
            rtt_ms: Some(12),
            loss_permille: 0,
            jitter_ms: 1,
            recv_kbps: 5_750,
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
    fn renders_all_phases_and_modals_at_standard_compact_and_degenerate_sizes() {
        let logs = vec![LogEntry {
            timestamp: "12:00:00".into(),
            level: Level::INFO,
            target: "server".into(),
            message: "Viewer #1 joined".into(),
        }];
        for (w, h) in [(120, 36), (80, 24), (80, 9), (20, 5), (1, 1), (0, 0)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();

            let mut picker_app = sample_app(AppPhase::StartupAudioPicker);
            let many_nodes: Vec<AudioTargetNode> = (0..25)
                .map(|i| AudioTargetNode {
                    id: 50 + i,
                    serial: Some(150 + i as u64),
                    kind: AudioNodeKind::Sink,
                    name: format!("alsa_output.test_{i}"),
                    display_name: format!("Device {i}"),
                    binary: None,
                })
                .collect();
            picker_app.open_audio_picker(many_nodes, &[1], true);
            terminal
                .draw(|f| render(f, &mut picker_app, &logs))
                .unwrap();

            let mut portal_app = sample_app(AppPhase::StartupPortalWait);
            terminal
                .draw(|f| render(f, &mut portal_app, &logs))
                .unwrap();

            let mut dash = sample_app(AppPhase::Dashboard);
            dash.ticket = "🚀日本語チケットテスト文字列0123456789abcdef".into();
            terminal.draw(|f| render(f, &mut dash, &logs)).unwrap();

            dash.modal = Modal::Help;
            terminal.draw(|f| render(f, &mut dash, &logs)).unwrap();

            dash.modal = Modal::NumericInput {
                target: InputTarget::FixedBitrate,
                title: "Set Fixed Video Bitrate",
                hint: "kbps or M".into(),
                buf: "12M".into(),
                error: None,
            };
            terminal.draw(|f| render(f, &mut dash, &logs)).unwrap();
        }
    }

    #[test]
    fn blocks_grayed_out_codecs_and_clips_hitboxes_at_compact_size() {
        let mut app = sample_app(AppPhase::Dashboard);
        assert!(app.try_select_codec(VideoCodec::Av1).is_none());
        assert!(app.active_toast().is_some());
        assert!(app.try_select_codec(VideoCodec::H265).is_none());
        assert!(matches!(
            app.try_select_codec(VideoCodec::H264),
            Some(UiCommand::SelectCodec(VideoCodec::H264))
        ));

        for (w, h) in [(120, 36), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| render(f, &mut app, &[])).unwrap();

            let cp = app.hitboxes.controls_pane;
            for &(_, r) in &app.hitboxes.codec_pills {
                assert!(r.x >= cp.x && r.right() <= cp.right());
                assert!(r.y >= cp.y && r.bottom() <= cp.bottom());
            }
            for &(_, r) in &app.hitboxes.rc_pills {
                assert!(r.x >= cp.x && r.right() <= cp.right());
                assert!(r.y >= cp.y && r.bottom() <= cp.bottom());
            }
            let copy_rect = app.hitboxes.copy_ticket_rect;
            if !copy_rect.is_empty() {
                assert!(buffer_text(&terminal, copy_rect).contains("Copy"));
            }
            // Clicking inside right pane must never trigger codec selection.
            let right_click = app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: cp.right() + 5,
                row: cp.y + 1,
                modifiers: KeyModifiers::NONE,
            });
            assert!(right_click.is_none());
        }
    }

    #[test]
    fn audio_picker_preserves_targets_on_refresh_and_ignores_input_while_loading() {
        let mk_node = |id, serial, name: &str| AudioTargetNode {
            id,
            serial: Some(serial),
            kind: AudioNodeKind::App,
            name: name.into(),
            display_name: name.into(),
            binary: None,
        };
        let mut app = sample_app(AppPhase::Dashboard);
        let n1 = mk_node(10, 100, "Game");
        let n2 = mk_node(11, 200, "Music");
        app.open_audio_picker(vec![n1.clone(), n2.clone()], &[3], false); // selects Music (serial 200)

        // Refresh with reordered list + missing n1: Music stays checked.
        app.update_audio_picker_nodes(vec![n2.clone()]);
        if let Modal::AudioPicker { selection, .. } = &app.modal {
            assert!(selection.is_node_selected(&n2));
        } else {
            panic!("expected AudioPicker");
        }
        // Refresh where all selected nodes vanish falls back safely to DefaultSink (NOT Disabled).
        app.update_audio_picker_nodes(vec![n1]);
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            Some(UiCommand::ApplyAudioSelection(
                AudioSelection::DefaultSinkMonitor
            ))
        ));

        // While loading, Enter/Space/r are ignored; Esc closes.
        app.open_audio_picker_loading(false);
        assert!(app.handle_key(key(KeyCode::Enter)).is_none());
        assert!(app.handle_key(key(KeyCode::Char(' '))).is_none());
        assert!(app.handle_key(key(KeyCode::Char('r'))).is_none());
        assert!(app.handle_key(key(KeyCode::Esc)).is_none());
        assert!(matches!(app.modal, Modal::None));
    }

    #[test]
    fn parses_inputs_handles_k_in_all_panes_clamps_scroll_and_cancels_repick() {
        assert_eq!(parse_bitrate_kbps("12000"), Ok(12_000));
        assert_eq!(parse_bitrate_kbps("12M"), Ok(12_000));
        assert_eq!(parse_bitrate_kbps("12.5mbps"), Ok(12_500));
        assert_eq!(parse_bitrate_kbps("500k"), Ok(500));
        assert!(parse_bitrate_kbps("50").is_err());
        assert!(parse_bitrate_kbps("abc").is_err());

        assert_eq!(parse_audio_bitrate_kbps("128"), Ok(128));
        assert_eq!(parse_audio_bitrate_kbps("128k"), Ok(128));
        assert_eq!(parse_audio_bitrate_kbps("128KBPS"), Ok(128));
        assert_eq!(
            parse_audio_bitrate_kbps(&OPUS_MIN_KBPS.to_string()),
            Ok(OPUS_MIN_KBPS)
        );
        assert_eq!(
            parse_audio_bitrate_kbps(&OPUS_MAX_KBPS.to_string()),
            Ok(OPUS_MAX_KBPS)
        );
        assert!(parse_audio_bitrate_kbps("128bps").is_err());
        assert!(parse_audio_bitrate_kbps("128kkkk").is_err());
        assert!(parse_audio_bitrate_kbps("128skbp").is_err());
        assert!(parse_audio_bitrate_kbps(&(OPUS_MIN_KBPS - 1).to_string()).is_err());
        assert!(parse_audio_bitrate_kbps(&(OPUS_MAX_KBPS + 1).to_string()).is_err());

        assert_eq!(parse_resolution("2560x1440"), Ok((2560, 1440)));
        assert_eq!(parse_resolution("1280X720"), Ok((1280, 720)));
        assert!(parse_resolution("100x100").is_err());
        assert!(parse_resolution("1920").is_err());

        let mut app = sample_app(AppPhase::Dashboard);
        assert!(app.handle_key(key(KeyCode::Char('l'))).is_none());
        assert!(app.logs_collapsed);
        app.handle_key(key(KeyCode::Char('l')));
        assert!(!app.logs_collapsed);

        // Toggle ABR <-> Fixed and ensure selection clamps when shrinking rows.
        app.selected_row = app.visible_rows().len() - 1;
        app.set_bitrate_mode(BitrateMode::Fixed);
        assert!(app.selected_row < app.visible_rows().len());

        // `k` navigates/scrolls in Viewers and Logs (never emits ForceKeyframe).
        app.handle_key(key(KeyCode::Tab)); // Viewers
        assert!(app.handle_key(key(KeyCode::Char('k'))).is_none());
        app.handle_key(key(KeyCode::Tab)); // Logs
        app.last_max_logs_scroll = 2;
        assert!(app.handle_key(key(KeyCode::Char('k'))).is_none());
        assert_eq!(app.logs_scroll_from_bottom, 1);
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.logs_scroll_from_bottom, 2);
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.logs_scroll_from_bottom, 0);

        // set_viewers clamps viewers_scroll.
        app.viewers_scroll = 5;
        app.set_viewers(vec![]);
        assert_eq!(app.viewers_scroll, 0);

        // Help and RepickPortalWait close on uppercase Q, and Repick emits CancelRepick.
        app.modal = Modal::Help;
        assert!(app.handle_key(key(KeyCode::Char('Q'))).is_none());
        assert!(matches!(app.modal, Modal::None));

        app.modal = Modal::RepickPortalWait;
        assert!(matches!(
            app.handle_key(key(KeyCode::Char('Q'))),
            Some(UiCommand::CancelRepick)
        ));
        assert!(matches!(app.modal, Modal::None));
    }

    #[test]
    fn sanitize_terminal_text_and_log_buffer_poison_recovery() {
        let dirty = "hello\x1b[2J\x1b]52;c;abcd\x07\x1b]0;title\u{009C}\x1bP1;2;dcs\x1b\\\x1b_apc\u{009C}\x1bXsos\x1b\\\x1b^pm\x1b\\\x1b(B\r\n\u{009B}31m\u{009D}0;t\x07world\x1b[31;1";
        let clean = sanitize_terminal_text(dirty);
        assert!(!clean.chars().any(|c| c.is_control()));
        assert_eq!(clean, "hello  world");
        for leaked in [
            "2J",
            "52;c;abcd",
            "title",
            "dcs",
            "apc",
            "sos",
            "pm",
            "31m",
            "31;1",
        ] {
            assert!(!clean.contains(leaked), "leaked {leaked:?} in {clean:?}");
        }
        // Stray ESC inside OSC must preserve BEL termination.
        assert_eq!(sanitize_terminal_text("a\x1b]0;x\x1by\x07b"), "ab");
        assert_eq!(sanitize_terminal_text("a\x1b]0;x\x1b\x1b\\b"), "ab");
        // ESC re-entry in Esc/EscIntermediate/Csi strips subsequent sequence payloads.
        assert_eq!(sanitize_terminal_text("\x1b\x1b[2Jhello"), "hello");
        assert_eq!(sanitize_terminal_text("\x1b\x1b]52;c;abcd\x07x"), "x");
        assert_eq!(sanitize_terminal_text("\x1b(\x1b[2Jhello"), "hello");
        assert_eq!(sanitize_terminal_text("\x1b[31\x1b]52;c;abcd\x07x"), "x");
        // CAN/SUB in Ground stays space-replaced; inside ESC/CSI it cancels back to Ground.
        assert_eq!(sanitize_terminal_text("a\x18b"), "a b");
        assert_eq!(sanitize_terminal_text("a\x1ab"), "a b");
        assert_eq!(sanitize_terminal_text("\x1b[31\x18ok"), "ok");
        assert_eq!(sanitize_terminal_text("\x1b[31\x1aok"), "ok");
        // 8-bit C1 introducers embedded in Esc/EscIntermediate/Csi abort and strip cleanly.
        assert_eq!(sanitize_terminal_text("\x1b\u{009B}2Jhello"), "hello");
        assert_eq!(sanitize_terminal_text("\x1b(\u{009B}2Jhello"), "hello");
        assert_eq!(sanitize_terminal_text("\x1b(\u{009D}52;c;abcd\x07x"), "x");
        assert_eq!(sanitize_terminal_text("\x1b[31\u{009D}52;c;abcd\x07x"), "x");
        assert_eq!(sanitize_terminal_text("\x1b[31\u{0090}1;2;dcs\x1b\\x"), "x");
        // Embedded C0 controls and DEL keep Esc/EscIntermediate active.
        assert_eq!(sanitize_terminal_text("\x1b\r[2Jhello"), "hello");
        assert_eq!(sanitize_terminal_text("\x1b\x7f[2Jhello"), "hello");
        assert_eq!(sanitize_terminal_text("\x1b(\rBhello"), "hello");

        let buf = LogBuffer::new();
        buf.poison_for_test();
        buf.push(LogEntry {
            timestamp: "00:00:00".into(),
            level: Level::INFO,
            target: "t".into(),
            message: "recovered".into(),
        });
        assert_eq!(buf.len(), 1);
        assert!(!buf.is_empty());
        assert_eq!(buf.snapshot()[0].message, "recovered");
    }

    #[test]
    fn numeric_input_ignores_ctrl_alt_help_pins_footer_and_audio_selection_non_empty() {
        let mut app = sample_app(AppPhase::Dashboard);
        app.modal = Modal::NumericInput {
            target: InputTarget::FixedBitrate,
            title: "Bitrate",
            hint: "hint".into(),
            buf: "100".into(),
            error: Some("bad".into()),
        };
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT));
        match &app.modal {
            Modal::NumericInput { buf, error, .. } => {
                assert_eq!(buf, "100");
                assert_eq!(error.as_deref(), Some("bad"));
            }
            other => panic!("expected NumericInput, got {other:?}"),
        }

        // Help modal keeps close hint visible on short terminals (80x12).
        app.modal = Modal::Help;
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|f| render(f, &mut app, &[])).unwrap();
        let text = buffer_text(&terminal, ratatui::layout::Rect::new(0, 0, 80, 12));
        assert!(
            text.contains("Press Esc, q, or ? to close"),
            "help footer clipped at 80x12: {text}"
        );

        // AudioPickerSelection empty Targets maps to Disabled; missing nodes fall back to DefaultSinkMonitor.
        assert_eq!(
            AudioPickerSelection::from_audio_selection(&AudioSelection::Targets(vec![])),
            AudioPickerSelection::Disabled
        );
        let node = AudioTargetNode {
            id: 42,
            serial: Some(420),
            kind: AudioNodeKind::Sink,
            name: "app.a".into(),
            display_name: "App A".into(),
            binary: None,
        };
        let sel = AudioPickerSelection::from_audio_selection(&AudioSelection::from_nodes(&[&node]));
        assert_eq!(
            sel.to_audio_selection(&[]),
            AudioSelection::DefaultSinkMonitor
        );
        assert_eq!(
            sel.to_audio_selection(std::slice::from_ref(&node)),
            AudioSelection::from_nodes(&[&node])
        );
    }

    #[test]
    fn golden_layout_invariants_across_terminal_sizes() {
        let logs = vec![LogEntry {
            timestamp: "12:34:56".into(),
            level: Level::INFO,
            target: "qs_sender".into(),
            message: "Streaming started".into(),
        }];

        // Standard 120x36 dashboard must show all primary panes, actions, and codecs cleanly.
        let mut dash = sample_app(AppPhase::Dashboard);
        dash.ticket = "qst1_golden_layout_ticket_0123456789".into();
        let mut term120 = Terminal::new(TestBackend::new(120, 36)).unwrap();
        term120.draw(|f| render(f, &mut dash, &logs)).unwrap();
        let text120 = buffer_text(&term120, ratatui::layout::Rect::new(0, 0, 120, 36));
        for landmark in [
            "QuicStreamer Host",
            "Controls",
            "Viewers",
            "Logs",
            "Copy",
            "H.264",
            "AV1",
            "CBR",
            "ABR",
        ] {
            assert!(
                text120.contains(landmark),
                "missing landmark {landmark:?} in 120x36 dashboard: {text120}"
            );
        }
        assert!(
            !text120.chars().any(|c| c.is_control()),
            "control character leaked into 120x36 buffer"
        );
        // Controls, viewers, and logs panes must not overlap.
        let cp = dash.hitboxes.controls_pane;
        let vp = dash.hitboxes.viewers_pane;
        let lp = dash.hitboxes.logs_pane;
        assert!(cp.width > 0 && cp.height > 0);
        assert!(vp.width > 0 && vp.height > 0);
        assert!(lp.width > 0 && lp.height > 0);
        assert!(cp.right() <= vp.x || vp.right() <= cp.x || cp.bottom() <= vp.y);
        assert!(cp.bottom() <= lp.y || lp.height == 0);

        // Compact 80x24 and short 80x9 remain control-free with non-overlapping Help footer.
        for (w, h) in [(80, 24), (80, 9)] {
            let mut app = sample_app(AppPhase::Dashboard);
            app.modal = Modal::Help;
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| render(f, &mut app, &logs)).unwrap();
            let txt = buffer_text(&t, ratatui::layout::Rect::new(0, 0, w, h));
            assert!(
                !txt.chars().any(|c| c.is_control()),
                "control character leaked at {w}x{h}"
            );
            assert!(
                txt.contains("Press Esc, q, or ? to close"),
                "Help close hint missing at {w}x{h}"
            );
        }
    }
}
