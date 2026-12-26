use qs_proto::VideoCodec;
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
    let row = vert.get(1).copied().unwrap_or(area);
    let horiz = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(100u16.saturating_sub(px) / 2),
            Constraint::Percentage(px),
            Constraint::Percentage(100u16.saturating_sub(px) / 2),
        ])
        .split(row);
    horiz.get(1).copied().unwrap_or(row)
}

fn truncate_middle(s: &str, head: usize, tail: usize) -> String {
    let count = s.chars().count();
    if count <= head.saturating_add(tail).saturating_add(1) {
        return s.to_string();
    }
    let prefix: String = s.chars().take(head).collect();
    let suffix: String = s.chars().skip(count.saturating_sub(tail)).collect();
    format!("{prefix}…{suffix}")
}

fn format_kbps(kbps: u32) -> String {
    if kbps >= 1_000 {
        format!("{:.2} Mbps", f64::from(kbps) / 1_000.0)
    } else {
        format!("{kbps} kbps")
    }
}

fn len_u16(s: &str) -> u16 {
    u16::try_from(s.chars().count()).unwrap_or(u16::MAX)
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
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(logs_height),
            Constraint::Length(1),
        ])
        .split(area);
    let (Some(&top_area), Some(&mid_area), Some(&logs_area), Some(&footer_area)) =
        (root.first(), root.get(1), root.get(2), root.get(3))
    else {
        return;
    };

    render_top_bar(frame, app, top_area);

    let main_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(mid_area);
    let (Some(&left_area), Some(&right_area)) = (main_cols.first(), main_cols.get(1)) else {
        return;
    };

    app.hitboxes.controls_pane = left_area;
    match app.phase {
        AppPhase::Setup => render_setup_controls(frame, app, left_area),
        AppPhase::Starting => render_starting_pane(frame, left_area),
        AppPhase::Live => render_frozen_spec(frame, app, left_area),
    }

    let right_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(9), Constraint::Min(5)])
        .split(right_area);
    let (Some(&tele_area), Some(&viewers_area)) = (right_rows.first(), right_rows.get(1)) else {
        return;
    };
    render_telemetry_pane(frame, app, tele_area);
    app.hitboxes.viewers_pane = viewers_area;
    render_viewers_pane(frame, app, viewers_area);

    app.hitboxes.logs_pane = logs_area;
    render_logs_pane(frame, app, logs, logs_area);
    render_footer(frame, app, footer_area);

    if !matches!(app.modal, Modal::None) {
        render_modal(frame, app, area);
    }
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
    let copy_width = len_u16(copy_label);
    let info_rect = if inner.width > copy_width.saturating_add(4) {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Fill(1), Constraint::Length(copy_width)])
            .split(inner);
        if let Some(&copy_col) = cols.get(1) {
            app.hitboxes.copy_ticket_rect = copy_col;
            frame.render_widget(
                Paragraph::new(Span::styled(
                    copy_label,
                    Style::default().fg(Color::Black).bg(ACCENT),
                )),
                copy_col,
            );
        }
        cols.first().copied().unwrap_or(inner)
    } else {
        inner
    };

    let status_span = match app.phase {
        AppPhase::Setup => Span::styled(
            " ⏸ STANDBY ",
            Style::default()
                .fg(Color::Black)
                .bg(WARN_COLOR)
                .add_modifier(Modifier::BOLD),
        ),
        AppPhase::Starting => Span::styled(
            " ◌ STARTING ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        AppPhase::Live => Span::styled(
            " ● LIVE ",
            Style::default()
                .fg(Color::Black)
                .bg(OK_COLOR)
                .add_modifier(Modifier::BOLD),
        ),
    };
    let enc_str = app
        .active_encoder_info()
        .map_or("none", |e| e.factory_name.as_str());
    let ticket_preview = truncate_middle(&sanitize_terminal_text(&app.ticket), 16, 6);
    let line = Line::from(vec![
        status_span,
        Span::raw("  "),
        Span::styled(
            format!("{} ({enc_str})", app.codec.display_name()),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  │  Ticket: "),
        Span::styled(ticket_preview, Style::default().fg(Color::White)),
    ]);
    frame.render_widget(Paragraph::new(line), info_rect);
}

fn render_setup_controls(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let focused = app.focus == FocusPane::Controls;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused { ACCENT } else { DIM }))
        .title(" Stream Setup (Standby) ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let rows = app.setup_rows();
    let selected = app.selected_row.min(rows.len().saturating_sub(1));
    app.selected_row = selected;
    if selected < app.controls_scroll {
        app.controls_scroll = selected;
    }
    let visible_h = usize::from(inner.height);
    if selected.saturating_sub(app.controls_scroll) >= visible_h {
        app.controls_scroll = selected.saturating_add(1).saturating_sub(visible_h);
    }

    let label_w: u16 = 13;
    let mut y = inner.y;
    for (idx, &row_kind) in rows.iter().enumerate().skip(app.controls_scroll) {
        if y >= inner.y.saturating_add(inner.height) {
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
            format!("{marker}{:<11}", row_label(row_kind)),
            label_style,
        )];

        match row_kind {
            ControlRow::Codec => {
                let mut cur_x = inner.x.saturating_add(label_w);
                for codec in VideoCodec::ALL {
                    let text = format!(" {} ", codec.display_name());
                    let pill_w = len_u16(&text);
                    let has_enc = app.registry.has_codec(codec);
                    let style = if codec == app.codec {
                        Style::default()
                            .fg(Color::Black)
                            .bg(ACCENT)
                            .add_modifier(Modifier::BOLD)
                    } else if has_enc {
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
                        app.hitboxes.codec_pills.push((codec, clipped));
                    }
                    spans.push(Span::styled(text, style));
                    spans.push(Span::raw(" "));
                    cur_x = cur_x.saturating_add(pill_w.saturating_add(1));
                }
            }
            ControlRow::Encoder => {
                let text = app
                    .active_encoder_info()
                    .map_or_else(|| "None".to_string(), DiscoveredEncoderLabel::label);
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
                    let pill_w = len_u16(&text);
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
                    cur_x = cur_x.saturating_add(pill_w.saturating_add(1));
                }
            }
            ControlRow::SpeedPreset => {
                if let Some(spec) = app
                    .active_encoder_info()
                    .and_then(|e| e.speed_spec.as_ref())
                {
                    let val = app.speed_preset.unwrap_or(spec.default_value);
                    spans.push(Span::styled(
                        format!("{val}/{} [{}]", spec.max, spec.property),
                        Style::default().fg(Color::White),
                    ));
                } else {
                    spans.push(Span::styled("N/A", Style::default().fg(DIM)));
                }
            }
            ControlRow::Qp => {
                let rc = app.effective_rate_control();
                if let Some(spec) = app.active_encoder_info().and_then(|e| e.qp_spec.as_ref()) {
                    let val = app.qp.unwrap_or(spec.default_value);
                    let style = if rc.uses_qp() {
                        Style::default().fg(Color::White)
                    } else {
                        Style::default().fg(DIM)
                    };
                    spans.push(Span::styled(
                        format!("{val} ({}..={})", spec.min, spec.max),
                        style,
                    ));
                } else {
                    spans.push(Span::styled("N/A", Style::default().fg(DIM)));
                }
            }
            ControlRow::Bitrate => {
                let style = if app.effective_rate_control().uses_bitrate() {
                    Style::default().fg(Color::White)
                } else {
                    Style::default().fg(DIM)
                };
                spans.push(Span::styled(
                    format!(
                        "{} ({} kbps)",
                        format_kbps(app.bitrate_kbps),
                        app.bitrate_kbps
                    ),
                    style,
                ));
            }
            ControlRow::Resolution => {
                spans.push(Span::styled(
                    format!("{}x{} max", app.max_width, app.max_height),
                    Style::default().fg(Color::White),
                ));
            }
            ControlRow::Fps => {
                spans.push(Span::styled(
                    format!("{} fps", app.fps),
                    Style::default().fg(Color::White),
                ));
            }
            ControlRow::AudioSource => {
                let label = sanitize_terminal_text(&app.audio_label);
                let style = if app.audio_disabled() {
                    Style::default().fg(DIM)
                } else {
                    Style::default().fg(Color::White)
                };
                spans.push(Span::styled(label, style));
            }
            ControlRow::AudioBitrate => {
                let style = if app.audio_disabled() {
                    Style::default().fg(DIM)
                } else {
                    Style::default().fg(Color::White)
                };
                spans.push(Span::styled(
                    format!("{} kbps Opus", app.audio_bitrate_bps / 1_000),
                    style,
                ));
            }
            ControlRow::StartStream => {
                app.hitboxes.start_button_rect = row_rect;
                spans = vec![Span::styled(
                    format!("{marker}[Enter / s] Start Streaming"),
                    Style::default()
                        .fg(Color::Black)
                        .bg(OK_COLOR)
                        .add_modifier(Modifier::BOLD),
                )];
            }
        }

        frame.render_widget(
            Paragraph::new(Line::from(spans).patch_style(row_bg)),
            row_rect,
        );
        y = y.saturating_add(1);
    }
}

trait DiscoveredEncoderLabel {
    fn label(&self) -> String;
}

impl DiscoveredEncoderLabel for crate::encoder::DiscoveredEncoder {
    fn label(&self) -> String {
        self.short_label()
    }
}

fn render_starting_pane(frame: &mut Frame<'_>, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(" Starting Stream ");
    let text = vec![
        Line::from(""),
        Line::from(Span::styled(
            "Choose a monitor or window in the system ScreenCast dialog…",
            Style::default().fg(Color::White),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "Press [Esc] to cancel and return to Setup.",
            Style::default().fg(DIM),
        )),
    ];
    frame.render_widget(
        Paragraph::new(text).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

fn render_frozen_spec(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(OK_COLOR))
        .title(" Active Stream (Locked — press [x] to stop & edit) ");
    let enc = app
        .active_encoder_info()
        .map_or_else(|| "none".to_string(), |e| e.short_label());
    let audio_line = if app.audio_disabled() {
        "Off (video only)".to_string()
    } else if app.audio_muted {
        format!("MUTED · {}", sanitize_terminal_text(&app.audio_label))
    } else {
        format!(
            "{} ({} kbps)",
            sanitize_terminal_text(&app.audio_label),
            app.audio_bitrate_bps / 1_000
        )
    };
    let lines = vec![
        Line::from(format!("Codec:      {}", app.codec.display_name())),
        Line::from(format!("Encoder:    {enc}")),
        Line::from(format!(
            "Rate Ctrl:  {}",
            app.effective_rate_control().display_name()
        )),
        Line::from(format!("Bitrate:    {}", format_kbps(app.bitrate_kbps))),
        Line::from(format!(
            "Resolution: {}x{} max",
            app.max_width, app.max_height
        )),
        Line::from(format!("FPS Cap:    {} fps", app.fps)),
        Line::from(vec![
            Span::raw("Audio:      "),
            Span::styled(
                audio_line,
                Style::default().fg(if app.audio_muted {
                    WARN_COLOR
                } else {
                    Color::White
                }),
            ),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: true }),
        area,
    );
}

const fn row_label(row: ControlRow) -> &'static str {
    match row {
        ControlRow::Codec => "Codec",
        ControlRow::Encoder => "Encoder",
        ControlRow::RateControl => "Rate Ctrl",
        ControlRow::SpeedPreset => "Speed",
        ControlRow::Qp => "QP/Qual",
        ControlRow::Bitrate => "Bitrate",
        ControlRow::Resolution => "Res Cap",
        ControlRow::Fps => "FPS Cap",
        ControlRow::AudioSource => "Audio",
        ControlRow::AudioBitrate => "Audio BR",
        ControlRow::StartStream => "Action",
    }
}

pub(super) fn viewer_path_badge(path: &qs_proto::ConnectionPath) -> (&'static str, Style) {
    match path {
        qs_proto::ConnectionPath::Direct(_) => ("Direct", Style::default().fg(OK_COLOR)),
        qs_proto::ConnectionPath::Relay(_) => ("Relay", Style::default().fg(WARN_COLOR)),
        qs_proto::ConnectionPath::Custom(_) => ("Custom", Style::default().fg(ACCENT)),
        qs_proto::ConnectionPath::Unknown => ("?", Style::default().fg(DIM)),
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
    let (Some(&stats_area), Some(&spark_area)) = (rows.first(), rows.get(1)) else {
        return;
    };

    let stats_line = Line::from(vec![
        Span::styled("Actual: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format_kbps(app.telemetry.actual_video_kbps),
            Style::default().fg(OK_COLOR).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  │  Target: ", Style::default().fg(Color::Gray)),
        Span::styled(format_kbps(app.bitrate_kbps), Style::default().fg(ACCENT)),
        if app.audio_muted {
            Span::styled(
                "  │  MUTED",
                Style::default().fg(WARN_COLOR).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw("")
        },
    ]);
    let mut line2_spans = vec![
        Span::styled("FPS: ", Style::default().fg(Color::Gray)),
        Span::raw(format!("{}", app.telemetry.encoded_fps)),
        Span::styled(" │ Aud: ", Style::default().fg(Color::Gray)),
        Span::raw(format!("{}k", app.telemetry.actual_audio_kbps)),
        Span::styled(" │ KF: ", Style::default().fg(Color::Gray)),
        Span::raw(format!("{}", app.telemetry.keyframes)),
    ];
    if let (Some(w), Some(h)) = (app.telemetry.output_width, app.telemetry.output_height) {
        line2_spans.push(Span::styled(" │ Out: ", Style::default().fg(Color::Gray)));
        line2_spans.push(Span::raw(format!("{w}x{h}")));
    }
    let stats_line2 = Line::from(line2_spans);
    frame.render_widget(Paragraph::new(vec![stats_line, stats_line2]), stats_area);

    let data: Vec<u64> = app.telemetry.video_kbps_history.iter().copied().collect();
    let max_val = data
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(u64::from(app.bitrate_kbps))
        .max(1_000);
    let spark = Sparkline::default()
        .data(&data)
        .max(max_val)
        .style(Style::default().fg(ACCENT));
    frame.render_widget(spark, spark_area);
}

fn render_viewers_pane(frame: &mut Frame<'_>, app: &mut TuiApp, area: Rect) {
    let focused = app.focus == FocusPane::Viewers;
    let title = format!(" Viewers ({}) ", app.viewers.len());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused { ACCENT } else { DIM }))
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
    let header = Row::new(["#", "Name", "Path", "RTT", "FPS", "Recv", "Codecs"])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD));

    let rows: Vec<Row<'_>> = app
        .viewers
        .iter()
        .skip(app.viewers_scroll)
        .map(|v| {
            let name = sanitize_terminal_text(v.name.as_deref().unwrap_or("anon"));
            let (path_short, path_style) = viewer_path_badge(&v.path);
            let rtt = v
                .rtt_ms
                .map_or_else(|| "—".to_string(), |r| format!("{r}ms"));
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
                Cell::from(format!("{}", v.decoded_fps)),
                Cell::from(format_kbps(v.recv_kbps)),
                Cell::from(codecs),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(3),
        Constraint::Min(8),
        Constraint::Length(7),
        Constraint::Length(6),
        Constraint::Length(4),
        Constraint::Length(10),
        Constraint::Min(10),
    ];
    frame.render_widget(Table::new(rows, widths).header(header).block(block), area);
}

fn render_logs_pane(frame: &mut Frame<'_>, app: &mut TuiApp, logs: &[LogEntry], area: Rect) {
    let focused = app.focus == FocusPane::Logs;
    let inner_h = usize::from(area.height.saturating_sub(2)).max(1);
    let total = logs.len();
    let max_scroll = total.saturating_sub(inner_h);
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
        .border_style(Style::default().fg(if focused { ACCENT } else { DIM }))
        .title(title);

    if app.logs_collapsed {
        frame.render_widget(block, area);
        return;
    }

    let end = total.saturating_sub(app.logs_scroll_from_bottom);
    let start = end.saturating_sub(inner_h);
    let lines: Vec<Line<'_>> = logs
        .get(start..end)
        .unwrap_or(&[])
        .iter()
        .map(|entry| {
            let lvl_color = match entry.level {
                Level::ERROR => ERR_COLOR,
                Level::WARN => WARN_COLOR,
                Level::INFO => OK_COLOR,
                Level::DEBUG | Level::TRACE => DIM,
            };
            Line::from(vec![
                Span::styled(format!("{} ", entry.timestamp), Style::default().fg(DIM)),
                Span::styled(
                    format!("{:<5} ", entry.level),
                    Style::default().fg(lvl_color),
                ),
                Span::styled(
                    format!("{}: ", sanitize_terminal_text(&entry.target)),
                    Style::default().fg(ACCENT),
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
        let p = Paragraph::new(Span::styled(
            sanitize_terminal_text(&toast.message),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(p, area);
        return;
    }
    let text = match app.phase {
        AppPhase::Setup => {
            "↑/↓ Select  ←/→ Adjust  Enter Edit/Start  s Start  c Copy  w Save  l Logs  ? Help  q Quit"
        }
        AppPhase::Starting => "Esc Cancel  c Copy  q Quit",
        AppPhase::Live => {
            "c Copy  f Keyframe  m Mute  x/Esc Stop  Tab Focus  l Logs  ? Help  q Quit"
        }
    };
    frame.render_widget(
        Paragraph::new(Span::styled(text, Style::default().fg(DIM))),
        area,
    );
}

fn render_modal(frame: &mut Frame<'_>, app: &TuiApp, area: Rect) {
    match &app.modal {
        Modal::None => {}
        Modal::Help => {
            let popup = centered_rect(64, 14, area);
            frame.render_widget(Clear, popup);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(" Keybindings ");
            let inner = block.inner(popup);
            frame.render_widget(block, popup);
            if inner.height == 0 {
                return;
            }
            let body_h = inner.height.saturating_sub(1);
            let parts = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(body_h), Constraint::Length(1)])
                .split(inner);
            let help_lines = vec![
                Line::from(
                    "Setup:  ↑/↓ Select row  ←/→ Cycle  Enter Edit or Start  s Start  w Save",
                ),
                Line::from(
                    "Live:   c Copy ticket  f Force keyframe  m Soft mute  x/Esc Stop to Setup",
                ),
                Line::from("Global: Tab Next pane  l Toggle logs  ? Help  q Quit"),
            ];
            if let Some(&body_area) = parts.first() {
                frame.render_widget(
                    Paragraph::new(help_lines).wrap(Wrap { trim: true }),
                    body_area,
                );
            }
            if let Some(&foot_area) = parts.get(1) {
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        "Press Esc, q, or ? to close",
                        Style::default().fg(ACCENT),
                    )),
                    foot_area,
                );
            }
        }
        Modal::NumericInput {
            title,
            hint,
            buf,
            error,
            target: _,
        } => {
            let popup = centered_rect(54, 7, area);
            frame.render_widget(Clear, popup);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(format!(" {title} "));
            let mut lines = vec![
                Line::from(Span::styled(hint.as_str(), Style::default().fg(DIM))),
                Line::from(Span::styled(
                    format!("> {}_", sanitize_terminal_text(buf)),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
            ];
            if let Some(err) = error {
                lines.push(Line::from(Span::styled(
                    sanitize_terminal_text(err),
                    Style::default().fg(ERR_COLOR),
                )));
            }
            frame.render_widget(Paragraph::new(lines).block(block), popup);
        }
        Modal::AudioPicker {
            nodes,
            cursor,
            selection,
            loading,
        } => {
            let popup = centered_rect(72, 16, area);
            frame.render_widget(Clear, popup);
            let inner_h = usize::from(popup.height.saturating_sub(2)).max(1);
            let mut items = vec![
                (
                    matches!(selection, super::state::AudioPickerSelection::Disabled),
                    "No audio (video only)".to_string(),
                ),
                (
                    matches!(selection, super::state::AudioPickerSelection::DefaultSink),
                    "Default system output sink (monitor)".to_string(),
                ),
            ];
            for node in nodes {
                items.push((
                    selection.is_node_selected(node),
                    format_audio_node_line(node),
                ));
            }
            let total = items.len();
            let clamped_cursor = (*cursor).min(total.saturating_sub(1));
            let scroll = if total <= inner_h {
                0
            } else {
                let half = inner_h / 2;
                clamped_cursor
                    .saturating_sub(half)
                    .min(total.saturating_sub(inner_h))
            };
            let title = if *loading || total <= inner_h {
                " Audio Source Picker (Space toggle · Enter apply · r refresh · Esc close) "
                    .to_string()
            } else {
                format!(
                    " Audio Source Picker ({}/{total} · Space toggle · Enter apply · r refresh · Esc close) ",
                    clamped_cursor.saturating_add(1)
                )
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(ACCENT))
                .title(title);
            if *loading {
                frame.render_widget(
                    Paragraph::new("Scanning PipeWire audio nodes…").block(block),
                    popup,
                );
                return;
            }
            let end = scroll.saturating_add(inner_h).min(total);
            let lines: Vec<Line<'_>> = items
                .into_iter()
                .enumerate()
                .skip(scroll)
                .take(end.saturating_sub(scroll))
                .map(|(i, (checked, label))| {
                    let marker = if i == clamped_cursor { "▸" } else { " " };
                    let box_str = if checked { "[x]" } else { "[ ]" };
                    let style = if i == clamped_cursor {
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    };
                    Line::from(Span::styled(format!("{marker} {box_str} {label}"), style))
                })
                .collect();
            frame.render_widget(Paragraph::new(lines).block(block), popup);
        }
    }
}
