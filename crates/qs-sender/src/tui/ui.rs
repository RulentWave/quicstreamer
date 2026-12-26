use qs_proto::{BitrateMode, CodecAvailability, VideoCodec};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Sparkline, Table, Wrap};
use tracing::Level;

use crate::audio_pw::{AudioNodeKind, AudioTargetNode};
use crate::config::RateControlMode;

use super::log_layer::{LogEntry, sanitize_terminal_text};
use super::state::{AppPhase, ControlRow, FocusPane, Modal, ToastKind, TuiApp};

const ACCENT: Color = Color::Cyan;
const DIM: Color = Color::DarkGray;
const OK_COLOR: Color = Color::Green;
const WARN_COLOR: Color = Color::Yellow;
const ERR_COLOR: Color = Color::Red;

/// Safe centered rectangle that never panics on tiny or zero-sized terminals.
fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let max_h = area.height.saturating_sub(2);
    let clamped_h = height.min(max_h);
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Fill(1),
            Constraint::Length(clamped_h),
            Constraint::Fill(1),
        ])
        .split(area);
    let px = percent_x.min(96);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100u16.saturating_sub(px)) / 2),
            Constraint::Percentage(px),
            Constraint::Percentage((100u16.saturating_sub(px)) / 2),
        ])
        .split(vert[1])[1]
}

/// Char-safe middle truncation that never slices inside a multi-byte UTF-8 character.
fn truncate_middle(s: &str, head: usize, tail: usize) -> String {
    let count = s.chars().count();
    if count <= head.saturating_add(tail).saturating_add(1) {
        return s.to_string();
    }
    let prefix: String = s.chars().take(head).collect();
    let suffix: String = s.chars().skip(count - tail).collect();
    format!("{prefix}…{suffix}")
}

fn format_kbps(kbps: u32) -> String {
    if kbps >= 1_000 {
        format!("{:.2} Mbps", f64::from(kbps) / 1_000.0)
    } else {
        format!("{kbps} kbps")
    }
}

fn format_mbps_compact(kbps: u32) -> String {
    if kbps.is_multiple_of(1_000) {
        format!("{}", kbps / 1_000)
    } else {
        format!("{:.1}", f64::from(kbps) / 1_000.0)
    }
}

fn format_audio_node_line(node: &AudioTargetNode) -> String {
    let display = sanitize_terminal_text(&node.display_name);
    let name = sanitize_terminal_text(&node.name);
    match node.kind {
        AudioNodeKind::App => {
            let bin = node
                .binary
                .as_deref()
                .map(|b| format!(" [{}]", sanitize_terminal_text(b)))
                .unwrap_or_default();
            format!("[{}] {display}{bin}", node.kind.label())
        }
        AudioNodeKind::Sink | AudioNodeKind::Source => {
            format!("[{}] {display} ({name})", node.kind.label())
        }
    }
}

pub fn render(frame: &mut Frame<'_>, app: &mut TuiApp, logs: &[LogEntry]) {
    let area = frame.area();
    app.hitboxes = Default::default();
    if area.width == 0 || area.height == 0 {
        return;
    }

    match app.phase {
        AppPhase::StartupAudioPicker => {
            render_startup_backdrop(frame, area, "Select audio source to begin streaming");
            render_modal(frame, app, area);
        }
        AppPhase::StartupPortalWait => {
            render_startup_backdrop(
                frame,
                area,
                "Waiting for xdg-desktop-portal ScreenCast selection... (Esc/q to cancel)",
            );
            render_portal_modal(
                frame,
                area,
                "Choose a monitor or window in the system dialog",
            );
        }
        AppPhase::Dashboard => {
            render_dashboard(frame, app, logs, area);
            if !matches!(app.modal, Modal::None) {
                render_modal(frame, app, area);
            }
        }
    }
}

fn render_startup_backdrop(frame: &mut Frame<'_>, area: Rect, subtitle: &str) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(" QuicStreamer Host ");
    let text = vec![
        Line::from(""),
        Line::from(Span::styled(subtitle, Style::default().fg(Color::Gray))),
    ];
    let p = Paragraph::new(text).block(block).wrap(Wrap { trim: true });
    frame.render_widget(p, area);
}

fn render_dashboard(frame: &mut Frame<'_>, app: &mut TuiApp, logs: &[LogEntry], area: Rect) {
    let logs_height = if app.logs_collapsed {
        3
    } else if area.height < 28 {
        6
    } else {
        8
    };

    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),           // Top session/ticket bar
            Constraint::Min(10),             // Main split
            Constraint::Length(logs_height), // Collapsible logs
            Constraint::Length(1),           // Footer keybindings
        ])
        .split(area);

    render_top_bar(frame, app, root[0]);

    let main_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(46), Constraint::Percentage(54)])
        .split(root[1]);

    app.hitboxes.controls_pane = main_cols[0];
    render_controls_pane(frame, app, main_cols[0]);

    let right_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(9), Constraint::Min(5)])
        .split(main_cols[1]);

    render_telemetry_pane(frame, app, right_rows[0]);
    app.hitboxes.viewers_pane = right_rows[1];
    render_viewers_pane(frame, app, right_rows[1]);

    app.hitboxes.logs_pane = root[2];
    render_logs_pane(frame, app, logs, root[2]);
    render_footer(frame, app, root[3]);
}

fn render_top_bar(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(" QuicStreamer Host ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let copy_label = " [c] Copy ";
    let copy_width = copy_label.len() as u16;
    let show_copy = inner.width > copy_width + 4;

    let info_rect = if show_copy {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Fill(1), Constraint::Length(copy_width)])
            .split(inner);
        app.hitboxes.copy_ticket_rect = cols[1];
        frame.render_widget(
            Paragraph::new(Span::styled(
                copy_label,
                Style::default().fg(Color::Black).bg(ACCENT),
            )),
            cols[1],
        );
        cols[0]
    } else {
        inner
    };

    let status_span = if app.telemetry.rebuilding {
        Span::styled(
            " ◌ REBUILDING ",
            Style::default()
                .fg(Color::Black)
                .bg(WARN_COLOR)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            " ● LIVE ",
            Style::default()
                .fg(Color::Black)
                .bg(OK_COLOR)
                .add_modifier(Modifier::BOLD),
        )
    };
    let res_str = match (app.telemetry.output_width, app.telemetry.output_height) {
        (Some(w), Some(h)) => format!("{w}x{h} @ {}fps", app.telemetry.encoded_fps),
        _ => format!("cap {}x{} @ {}fps", app.max_width, app.max_height, app.fps),
    };
    let enc_str = app
        .active_encoder_info()
        .map(|e| e.factory_name.clone())
        .unwrap_or_else(|| "none".into());
    let ticket_preview = truncate_middle(&sanitize_terminal_text(&app.ticket), 16, 6);

    let line = Line::from(vec![
        status_span,
        Span::raw(format!(
            "  Up {}  │  {res_str}  │  ",
            app.telemetry.uptime_str()
        )),
        Span::styled(
            format!("{} ({enc_str})", app.active_codec.display_name()),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  │  Ticket: "),
        Span::styled(ticket_preview, Style::default().fg(Color::White)),
    ]);
    frame.render_widget(Paragraph::new(line), info_rect);
}

fn render_controls_pane(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let focused = app.focus == FocusPane::Controls;
    let border_color = if focused { ACCENT } else { DIM };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(" Stream & Encoder Controls ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let rows = app.visible_rows();
    if rows.is_empty() {
        return;
    }
    let selected = app.selected_row.min(rows.len() - 1);
    app.selected_row = selected;

    // Determine optional codec subtitle (auto-downgrade or grayed-out explanation).
    let mut codec_reasons: Vec<String> = VideoCodec::ALL
        .into_iter()
        .filter_map(|c| app.unavailable_codec_reason(c))
        .collect();
    if let Some(forced) = app.force_codec {
        codec_reasons.insert(0, format!("forced to {}", forced.display_name()));
    } else if app.active_codec != app.preferred_codec {
        codec_reasons.insert(
            0,
            format!(
                "auto-downgraded from {}",
                app.preferred_codec.display_name()
            ),
        );
    }
    let has_codec_sub = !codec_reasons.is_empty();

    // Keep selected row inside visible viewport on compact terminals.
    let row_height = |r: ControlRow| -> usize {
        if r == ControlRow::Codec && has_codec_sub {
            2
        } else {
            1
        }
    };
    if selected < app.controls_scroll {
        app.controls_scroll = selected;
    }
    loop {
        let used: usize = rows[app.controls_scroll..=selected]
            .iter()
            .map(|&r| row_height(r))
            .sum();
        if used <= inner.height as usize || app.controls_scroll >= selected {
            break;
        }
        app.controls_scroll += 1;
    }

    let label_w = 13u16;
    let mut y = inner.y;

    for (idx, row_kind) in rows.into_iter().enumerate().skip(app.controls_scroll) {
        if y >= inner.y + inner.height {
            break;
        }
        let is_sel = focused && idx == selected;
        let row_rect = Rect {
            x: inner.x,
            y,
            width: inner.width,
            height: 1,
        };
        app.hitboxes.control_rows.push((row_kind, row_rect));

        let marker = if is_sel { "▸ " } else { "  " };
        let label_style = if is_sel {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let row_bg = if is_sel {
            Style::default().bg(Color::Rgb(28, 42, 54))
        } else {
            Style::default()
        };

        let mut spans = vec![Span::styled(
            format!(
                "{marker}{:<width$}",
                row_label(row_kind),
                width = label_w as usize - 2
            ),
            label_style,
        )];

        match row_kind {
            ControlRow::Codec => {
                let mut cur_x = inner.x.saturating_add(label_w);
                for codec in VideoCodec::ALL {
                    let text = format!(" {} ", codec.display_name());
                    let pill_w = text.len() as u16;
                    let avail = app.codec_availability(codec);
                    let style = if codec == app.active_codec {
                        Style::default()
                            .fg(Color::Black)
                            .bg(ACCENT)
                            .add_modifier(Modifier::BOLD)
                    } else if avail == CodecAvailability::Available {
                        if codec == app.preferred_codec {
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::UNDERLINED)
                        } else {
                            Style::default().fg(Color::White)
                        }
                    } else {
                        Style::default().fg(DIM)
                    };
                    let clipped = Rect {
                        x: cur_x,
                        y,
                        width: pill_w,
                        height: 1,
                    }
                    .intersection(row_rect);
                    if !clipped.is_empty() {
                        app.hitboxes.codec_pills.push((codec, clipped));
                    }
                    spans.push(Span::styled(text, style));
                    spans.push(Span::raw(" "));
                    cur_x = cur_x.saturating_add(pill_w + 1);
                }
                let line = Line::from(spans).patch_style(row_bg);
                frame.render_widget(Paragraph::new(line), row_rect);
                y += 1;

                if has_codec_sub && y < inner.y + inner.height {
                    let sub_rect = Rect {
                        x: inner.x,
                        y,
                        width: inner.width,
                        height: 1,
                    };
                    let sub = Line::from(Span::styled(
                        format!(
                            "{}{}",
                            " ".repeat(label_w as usize),
                            codec_reasons.join(" · ")
                        ),
                        Style::default().fg(DIM),
                    ));
                    frame.render_widget(Paragraph::new(sub), sub_rect);
                    y += 1;
                }
                continue;
            }
            ControlRow::Encoder => {
                let over = app
                    .encoder_overrides
                    .get(app.active_codec.config_key())
                    .map(String::as_str);
                let text = match (over, app.active_encoder_info()) {
                    (None, Some(e)) => format!("Auto → {}", e.short_label()),
                    (Some(_), Some(e)) => format!("{} (pinned)", e.short_label()),
                    (None, None) => "Auto (none)".into(),
                    (Some(f), None) => format!("{f} (missing)"),
                };
                spans.push(Span::styled(text, Style::default().fg(Color::White)));
            }
            ControlRow::RateControl => {
                let active_rc = app.effective_rate_control();
                let mut cur_x = inner.x.saturating_add(label_w);
                for rc in RateControlMode::ALL {
                    let supported = app
                        .active_encoder_info()
                        .is_some_and(|e| e.supports_rate_control(rc));
                    let text = format!(" {} ", rc.display_name());
                    let pill_w = text.len() as u16;
                    let style = if rc == active_rc {
                        Style::default()
                            .fg(Color::Black)
                            .bg(ACCENT)
                            .add_modifier(Modifier::BOLD)
                    } else if supported {
                        Style::default().fg(Color::White)
                    } else {
                        Style::default().fg(DIM)
                    };
                    let clipped = Rect {
                        x: cur_x,
                        y,
                        width: pill_w,
                        height: 1,
                    }
                    .intersection(row_rect);
                    if !clipped.is_empty() {
                        app.hitboxes.rc_pills.push((rc, clipped));
                    }
                    spans.push(Span::styled(text, style));
                    spans.push(Span::raw(" "));
                    cur_x = cur_x.saturating_add(pill_w + 1);
                }
            }
            ControlRow::SpeedPreset => {
                if let Some(spec) = app
                    .active_encoder_info()
                    .and_then(|e| e.speed_spec.as_ref())
                {
                    let val = app.speed_preset.unwrap_or(spec.default_value);
                    let hint = if spec.lower_is_better_quality {
                        if val <= spec.min + 1 {
                            "Quality"
                        } else if val >= spec.max.saturating_sub(1) {
                            "Fast"
                        } else {
                            "Balanced"
                        }
                    } else {
                        "Preset"
                    };
                    spans.push(Span::styled(
                        format!("{val}/{} ({hint})  [{}]", spec.max, spec.property),
                        Style::default().fg(Color::White),
                    ));
                } else {
                    spans.push(Span::styled(
                        "N/A (not exposed by encoder)",
                        Style::default().fg(DIM),
                    ));
                }
            }
            ControlRow::Qp => {
                let rc = app.effective_rate_control();
                if let Some(spec) = app.active_encoder_info().and_then(|e| e.qp_spec.as_ref()) {
                    let val = app.qp.unwrap_or(spec.default_value);
                    if rc.uses_qp() {
                        spans.push(Span::styled(
                            format!("{val} ({}..={}) [Enter to type]", spec.min, spec.max),
                            Style::default().fg(Color::White),
                        ));
                    } else {
                        spans.push(Span::styled(
                            format!("{val} (inactive in {})", rc.display_name()),
                            Style::default().fg(DIM),
                        ));
                    }
                } else {
                    spans.push(Span::styled("N/A", Style::default().fg(DIM)));
                }
            }
            ControlRow::BitrateMode => {
                let mode_str = app.bitrate_mode.display_name();
                let rc = app.effective_rate_control();
                let note = if !rc.uses_bitrate() {
                    " (ignored in CQP)"
                } else {
                    ""
                };
                let color = if !rc.uses_bitrate() {
                    DIM
                } else {
                    Color::White
                };
                spans.push(Span::styled(
                    format!("{mode_str}{note}"),
                    Style::default().fg(color),
                ));
            }
            ControlRow::BitrateTarget => {
                let color = if app.effective_rate_control().uses_bitrate() {
                    Color::White
                } else {
                    DIM
                };
                spans.push(Span::styled(
                    format!(
                        "{} ({} kbps) [←/→ · Enter]",
                        format_kbps(app.fixed_bitrate_kbps),
                        app.fixed_bitrate_kbps
                    ),
                    Style::default().fg(color),
                ));
            }
            ControlRow::AbrMin => {
                let color = if app.effective_rate_control().uses_bitrate() {
                    Color::White
                } else {
                    DIM
                };
                spans.push(Span::styled(
                    format!(
                        "{} ({} kbps) [Enter]",
                        format_kbps(app.abr_min_kbps),
                        app.abr_min_kbps
                    ),
                    Style::default().fg(color),
                ));
            }
            ControlRow::AbrMax => {
                let color = if app.effective_rate_control().uses_bitrate() {
                    Color::White
                } else {
                    DIM
                };
                spans.push(Span::styled(
                    format!(
                        "{} ({} kbps) [Enter]",
                        format_kbps(app.abr_max_kbps),
                        app.abr_max_kbps
                    ),
                    Style::default().fg(color),
                ));
            }
            ControlRow::Resolution => {
                spans.push(Span::styled(
                    format!("{}x{} max [←/→ · Enter]", app.max_width, app.max_height),
                    Style::default().fg(Color::White),
                ));
            }
            ControlRow::Fps => {
                spans.push(Span::styled(
                    format!("{} fps [←/→ · Enter]", app.fps),
                    Style::default().fg(Color::White),
                ));
            }
            ControlRow::AudioSource => {
                let label = sanitize_terminal_text(&app.audio_label);
                let status = if app.audio_disabled {
                    Span::styled(label, Style::default().fg(DIM))
                } else if app.audio_muted {
                    Span::styled(format!("MUTED · {label}"), Style::default().fg(WARN_COLOR))
                } else {
                    Span::styled(label, Style::default().fg(Color::White))
                };
                spans.push(status);
            }
            ControlRow::AudioBitrate => {
                let color = if app.audio_disabled {
                    DIM
                } else {
                    Color::White
                };
                spans.push(Span::styled(
                    format!("{} kbps Opus [←/→ · Enter]", app.audio_bitrate_bps / 1_000),
                    Style::default().fg(color),
                ));
            }
        }

        let line = Line::from(spans).patch_style(row_bg);
        frame.render_widget(Paragraph::new(line), row_rect);
        y += 1;
    }
}

fn row_label(row: ControlRow) -> &'static str {
    match row {
        ControlRow::Codec => "Codec",
        ControlRow::Encoder => "Encoder",
        ControlRow::RateControl => "Rate Ctrl",
        ControlRow::SpeedPreset => "Speed",
        ControlRow::Qp => "QP/Qual",
        ControlRow::BitrateMode => "BR Mode",
        ControlRow::BitrateTarget => "Target BR",
        ControlRow::AbrMin => "ABR Min",
        ControlRow::AbrMax => "ABR Max",
        ControlRow::Resolution => "Res Cap",
        ControlRow::Fps => "FPS Cap",
        ControlRow::AudioSource => "Audio",
        ControlRow::AudioBitrate => "Audio BR",
    }
}

fn render_telemetry_pane(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(DIM))
        .title(" Telemetry (Video Output, 60s) ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(inner);

    let mode_tag = match app.bitrate_mode {
        BitrateMode::Abr => format!(
            "ABR {}-{}M",
            format_mbps_compact(app.abr_min_kbps),
            format_mbps_compact(app.abr_max_kbps)
        ),
        BitrateMode::Fixed => "Fixed".into(),
    };
    let stats_line = Line::from(vec![
        Span::styled("Actual: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format_kbps(app.telemetry.actual_video_kbps),
            Style::default().fg(OK_COLOR).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  │  Target: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{} ({mode_tag})", format_kbps(app.current_target_kbps)),
            Style::default().fg(ACCENT),
        ),
    ]);
    let stats_line2 = Line::from(vec![
        Span::styled("FPS: ", Style::default().fg(Color::Gray)),
        Span::raw(format!("{}", app.telemetry.encoded_fps)),
        Span::styled("  │  Audio: ", Style::default().fg(Color::Gray)),
        Span::raw(format!("{} kbps", app.telemetry.actual_audio_kbps)),
        Span::styled("  │  Keyframes: ", Style::default().fg(Color::Gray)),
        Span::raw(format!("{}", app.telemetry.keyframes)),
    ]);
    frame.render_widget(Paragraph::new(vec![stats_line, stats_line2]), rows[0]);

    let data: Vec<u64> = app.telemetry.video_kbps_history.iter().copied().collect();
    let max_val = data
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(u64::from(app.current_target_kbps))
        .max(1_000);
    let spark = Sparkline::default()
        .data(&data)
        .max(max_val)
        .style(Style::default().fg(ACCENT));
    frame.render_widget(spark, rows[1]);
}

fn render_viewers_pane(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let focused = app.focus == FocusPane::Viewers;
    let border_color = if focused { ACCENT } else { DIM };
    let title = format!(" Viewers ({}) ", app.viewers.len());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(title);

    if app.viewers.is_empty() {
        app.viewers_scroll = 0;
        let p = Paragraph::new(Line::from(Span::styled(
            "Waiting for viewers… press [c] to copy the session ticket.",
            Style::default().fg(DIM),
        )))
        .block(block);
        frame.render_widget(p, area);
        return;
    }

    let max_scroll = app.viewers.len().saturating_sub(1);
    if app.viewers_scroll > max_scroll {
        app.viewers_scroll = max_scroll;
    }

    let header = Row::new(["#", "Name", "Path", "RTT", "Loss", "FPS", "Recv", "Codecs"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));

    let rows: Vec<Row<'_>> = app
        .viewers
        .iter()
        .skip(app.viewers_scroll)
        .map(|v| {
            let name = sanitize_terminal_text(v.name.as_deref().unwrap_or("anon"));
            let path_style = if v.path.is_direct() {
                Style::default().fg(OK_COLOR)
            } else {
                Style::default().fg(WARN_COLOR)
            };
            let path_short = if v.path.is_direct() {
                "Direct"
            } else if v.path.is_relay() {
                "Relay"
            } else {
                "?"
            };
            let rtt = v
                .rtt_ms
                .map(|r| format!("{r}ms"))
                .unwrap_or_else(|| "—".into());
            let loss = format!("{:.1}%", f64::from(v.loss_permille) / 10.0);
            let recv = format_kbps(v.recv_kbps);
            let codecs = v
                .supported_video
                .iter()
                .map(|c| c.display_name())
                .collect::<Vec<_>>()
                .join(" ");
            Row::new([
                Cell::from(format!("{}", v.id)),
                Cell::from(name),
                Cell::from(Span::styled(path_short, path_style)),
                Cell::from(rtt),
                Cell::from(loss),
                Cell::from(format!("{}", v.decoded_fps)),
                Cell::from(recv),
                Cell::from(codecs),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(3),
        Constraint::Min(8),
        Constraint::Length(7),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(4),
        Constraint::Length(10),
        Constraint::Min(10),
    ];
    let table = Table::new(rows, widths).header(header).block(block);
    frame.render_widget(table, area);
}

fn render_logs_pane(frame: &mut Frame<'_>, app: &mut TuiApp, logs: &[LogEntry], area: Rect) {
    let focused = app.focus == FocusPane::Logs;
    let border_color = if focused { ACCENT } else { DIM };
    let inner_h = area.height.saturating_sub(2) as usize;
    let total = logs.len();
    let max_scroll = total.saturating_sub(inner_h.max(1));
    app.last_max_logs_scroll = max_scroll;
    if app.logs_scroll_from_bottom > max_scroll {
        app.logs_scroll_from_bottom = max_scroll;
    }

    let title = if app.logs_collapsed {
        format!(" Logs ({total}) [l expand] ")
    } else if app.logs_scroll_from_bottom > 0 {
        format!(
            " Logs ({total}) [scrolled +{} · End live · l collapse] ",
            app.logs_scroll_from_bottom
        )
    } else {
        format!(" Logs ({total}) [l collapse] ")
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(title);

    let end = total.saturating_sub(app.logs_scroll_from_bottom);
    let start = end.saturating_sub(inner_h.max(1));

    let lines: Vec<Line<'_>> = logs[start..end]
        .iter()
        .map(|entry| {
            let lvl_style = match entry.level {
                Level::ERROR => Style::default().fg(ERR_COLOR).add_modifier(Modifier::BOLD),
                Level::WARN => Style::default().fg(WARN_COLOR),
                Level::INFO => Style::default().fg(OK_COLOR),
                Level::DEBUG | Level::TRACE => Style::default().fg(DIM),
            };
            Line::from(vec![
                Span::styled(format!("{} ", entry.timestamp), Style::default().fg(DIM)),
                Span::styled(format!("{:<5} ", entry.level), lvl_style),
                Span::styled(
                    format!("{}: ", sanitize_terminal_text(&entry.target)),
                    Style::default().fg(Color::Gray),
                ),
                Span::raw(sanitize_terminal_text(&entry.message)),
            ])
        })
        .collect();

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_footer(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    if let Some(toast) = app.active_toast() {
        let color = match toast.kind {
            ToastKind::Info => OK_COLOR,
            ToastKind::Warn => WARN_COLOR,
            ToastKind::Error => ERR_COLOR,
        };
        let line = Line::from(Span::styled(
            format!(" {} ", sanitize_terminal_text(&toast.message)),
            Style::default()
                .fg(Color::Black)
                .bg(color)
                .add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(Paragraph::new(line), area);
        return;
    }

    let help = "Tab Pane · ↑↓ Move · ←→/-+ Adjust · Enter Type · [f] Keyframe · [c] Copy · [s] Save · [a] Audio · [m] Mute · [r] Repick · [l] Logs · [?] Help · [q] Quit";
    frame.render_widget(
        Paragraph::new(Span::styled(help, Style::default().fg(DIM))),
        area,
    );
}

fn render_portal_modal(frame: &mut Frame<'_>, area: Rect, text: &str) {
    let rect = centered_rect(60, 7, area);
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(WARN_COLOR))
        .title(" ScreenCast Portal ");
    let p = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(text, Style::default().fg(Color::White))),
        Line::from(""),
        Line::from(Span::styled(
            "Press Esc or q to cancel",
            Style::default().fg(DIM),
        )),
    ])
    .block(block)
    .wrap(Wrap { trim: true });
    frame.render_widget(p, rect);
}

fn render_modal(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    match &app.modal {
        Modal::None => {}
        Modal::RepickPortalWait => {
            render_portal_modal(frame, area, "Waiting for xdg-desktop-portal selection…");
        }
        Modal::NumericInput {
            title,
            hint,
            buf,
            error,
            ..
        } => {
            let rect = centered_rect(52, 8, area);
            if rect.width == 0 || rect.height == 0 {
                return;
            }
            frame.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(format!(" {title} "));
            let mut lines = vec![
                Line::from(Span::styled(hint.clone(), Style::default().fg(DIM))),
                Line::from(""),
                Line::from(vec![
                    Span::styled("> ", Style::default().fg(ACCENT)),
                    Span::styled(
                        format!("{buf}█"),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
            ];
            if let Some(err) = error {
                lines.push(Line::from(Span::styled(
                    err.clone(),
                    Style::default().fg(ERR_COLOR),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "Enter apply · Esc cancel",
                    Style::default().fg(DIM),
                )));
            }
            frame.render_widget(Paragraph::new(lines).block(block), rect);
        }
        Modal::AudioPicker {
            nodes,
            cursor,
            selection,
            loading,
            startup,
        } => {
            let total = nodes.len() + 2;
            let desired_h = (total as u16).saturating_add(5).max(8);
            let rect = centered_rect(72, desired_h, area);
            if rect.width == 0 || rect.height == 0 {
                return;
            }
            frame.render_widget(Clear, rect);
            let title = if *startup {
                " Audio Source Selection (Startup) "
            } else {
                " Switch Audio Source "
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(title);

            if *loading {
                let p = Paragraph::new(vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "Querying PipeWire audio nodes… (Esc/q to cancel)",
                        Style::default().fg(DIM),
                    )),
                ])
                .block(block);
                frame.render_widget(p, rect);
                return;
            }

            let inner_h = rect.height.saturating_sub(2) as usize;
            let footer_rows = usize::from(inner_h >= 2).saturating_add(usize::from(inner_h >= 3));
            let list_cap = inner_h.saturating_sub(footer_rows).max(1);
            let cur = (*cursor).min(total.saturating_sub(1));
            let scroll_start = if cur >= list_cap {
                (cur + 1).saturating_sub(list_cap)
            } else {
                0
            };
            let scroll_end = (scroll_start + list_cap).min(total);

            let mut lines = Vec::with_capacity(list_cap + footer_rows);
            for i in scroll_start..scroll_end {
                let arrow = if i == cur { "▸" } else { " " };
                let is_on = match i {
                    0 => matches!(selection, super::state::AudioPickerSelection::Disabled),
                    1 => matches!(selection, super::state::AudioPickerSelection::DefaultSink),
                    n => selection.is_node_selected(&nodes[n - 2]),
                };
                let mark = if is_on { "x" } else { " " };
                let label = match i {
                    0 => "No audio (video only)".to_string(),
                    1 => "Default system output sink (monitor)".to_string(),
                    n => format_audio_node_line(&nodes[n - 2]),
                };
                let style = if i == cur {
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                lines.push(Line::from(Span::styled(
                    format!("{arrow} [{mark}] {label}"),
                    style,
                )));
            }
            if inner_h >= 3 {
                lines.push(Line::from(""));
            }
            if inner_h >= 2 {
                let cancel_hint = if *startup { "q Quit" } else { "Esc Cancel" };
                lines.push(Line::from(Span::styled(
                    format!(
                        "↑/↓ Move · Space Toggle · a All · r Refresh · Enter Confirm · {cancel_hint}"
                    ),
                    Style::default().fg(DIM),
                )));
            }
            frame.render_widget(Paragraph::new(lines).block(block), rect);
        }
        Modal::Help => {
            let rect = centered_rect(68, 16, area);
            if rect.width == 0 || rect.height == 0 {
                return;
            }
            frame.render_widget(Clear, rect);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(" Keyboard & Mouse Help ");
            let inner = block.inner(rect);
            frame.render_widget(block, rect);
            let body = vec![
                Line::from(
                    "Navigation:  Tab switches pane · ↑/↓ or j/k moves · Mouse click/scroll",
                ),
                Line::from("Adjust:      ←/→ or -/+ (or [/]) changes value (Shift = coarse step)"),
                Line::from("Exact input: Enter on bitrate, Audio BR, QP, res, or FPS to type"),
                Line::from("Logs:        l collapse/expand · PgUp/PgDn scroll · End/G live tail"),
                Line::from("Codecs:      Grayed-out codecs lack host encoder or viewer support"),
                Line::from("             New viewer lacking active codec triggers auto-downgrade;"),
                Line::from("             leaving auto-upgrades back to your preferred codec."),
                Line::from("Actions:     f Force keyframe · c Copy ticket · s Save config.toml"),
                Line::from("             a Switch audio · m Mute/unmute audio · r Repick screen"),
                Line::from("             q / Ctrl+C Quit"),
            ];
            let footer = Line::from(Span::styled(
                "Press Esc, q, or ? to close",
                Style::default().fg(DIM),
            ));
            let inner_h = inner.height as usize;
            let mut lines = Vec::new();
            if inner_h == 0 {
                return;
            } else if inner_h == 1 {
                lines.push(footer);
            } else {
                let body_room = inner_h - 1;
                if body_room > body.len() {
                    let pad = body_room - body.len();
                    lines.extend(body);
                    for _ in 0..pad {
                        lines.push(Line::from(""));
                    }
                } else {
                    lines.extend(body.into_iter().take(body_room));
                }
                lines.push(footer);
            }
            frame.render_widget(Paragraph::new(lines), inner);
        }
    }
}
