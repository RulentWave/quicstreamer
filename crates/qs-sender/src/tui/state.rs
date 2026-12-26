use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use qs_proto::VideoCodec;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use crate::audio_pw::{AudioSelection, AudioTargetNode};
use crate::config::{
    EncoderProfile, MAX_AUDIO_BITRATE_BPS, MAX_AV1_HEIGHT, MAX_AV1_WIDTH, MAX_FPS,
    MAX_VIDEO_BITRATE_KBPS, MIN_AUDIO_BITRATE_BPS, MIN_DIM, MIN_FPS, MIN_VIDEO_BITRATE_KBPS,
    RateControlMode,
};
use crate::encoder::{DiscoveredEncoder, EncoderRegistry};
use crate::server::ViewerPathInfo;

pub const SPARKLINE_SAMPLES: usize = 60;
pub const OPUS_MIN_KBPS: u32 = MIN_AUDIO_BITRATE_BPS / 1_000;
pub const OPUS_MAX_KBPS: u32 = MAX_AUDIO_BITRATE_BPS / 1_000;
const TOAST_DURATION: Duration = Duration::from_secs(3);

/// Explicit top-level lifecycle phase for the Configure-First host TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppPhase {
    Setup,
    Starting,
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Controls,
    Viewers,
    Logs,
}

impl FocusPane {
    pub const fn next(self) -> Self {
        match self {
            Self::Controls => Self::Viewers,
            Self::Viewers => Self::Logs,
            Self::Logs => Self::Controls,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRow {
    Codec,
    Encoder,
    RateControl,
    SpeedPreset,
    Qp,
    Bitrate,
    Resolution,
    Fps,
    AudioSource,
    AudioBitrate,
    StartStream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputTarget {
    Bitrate,
    Resolution,
    Fps,
    Qp,
    AudioBitrate,
}

/// Non-empty set of PipeWire target IDs so `AudioPickerSelection::Targets` can
/// never represent an ambiguous empty selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonEmptyTargets(BTreeSet<String>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetainOutcome {
    Unchanged,
    RemovedSome(usize),
    BecameEmpty,
}

impl NonEmptyTargets {
    pub fn try_new(set: BTreeSet<String>) -> Option<Self> {
        if set.is_empty() {
            None
        } else {
            Some(Self(set))
        }
    }

    pub fn singleton(id: String) -> Self {
        let mut set = BTreeSet::new();
        set.insert(id);
        Self(set)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.contains(id)
    }

    pub fn toggle(&mut self, id: String) -> bool {
        if !self.0.remove(&id) {
            self.0.insert(id);
        }
        !self.0.is_empty()
    }

    pub fn retain(&mut self, f: impl FnMut(&String) -> bool) -> RetainOutcome {
        let before = self.0.len();
        self.0.retain(f);
        let after = self.0.len();
        if after == 0 {
            RetainOutcome::BecameEmpty
        } else if after < before {
            RetainOutcome::RemovedSome(before - after)
        } else {
            RetainOutcome::Unchanged
        }
    }
}

/// Identity-keyed selection inside `Modal::AudioPicker`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPickerSelection {
    Disabled,
    DefaultSink,
    Targets(NonEmptyTargets),
}

impl AudioPickerSelection {
    pub fn from_audio_selection(sel: &AudioSelection) -> Self {
        match sel {
            AudioSelection::Disabled => Self::Disabled,
            AudioSelection::DefaultSinkMonitor => Self::DefaultSink,
            AudioSelection::Targets(targets) => {
                NonEmptyTargets::try_new(targets.iter().map(|t| t.target_object.clone()).collect())
                    .map_or(Self::Disabled, Self::Targets)
            }
        }
    }

    pub fn is_node_selected(&self, node: &AudioTargetNode) -> bool {
        matches!(self, Self::Targets(set) if set.contains(&node.pipewire_target()))
    }

    pub fn to_audio_selection(&self, nodes: &[AudioTargetNode]) -> AudioSelection {
        match self {
            Self::Disabled => AudioSelection::Disabled,
            Self::DefaultSink => AudioSelection::DefaultSinkMonitor,
            Self::Targets(set) => {
                let chosen: Vec<&AudioTargetNode> = nodes
                    .iter()
                    .filter(|n| set.contains(&n.pipewire_target()))
                    .collect();
                if chosen.is_empty() {
                    AudioSelection::Disabled
                } else {
                    AudioSelection::from_nodes(&chosen)
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    StartStreaming,
    CancelStarting,
    StopStreaming,
    RefreshAudioNodes,
    ApplyAudioSelection(AudioSelection),
    ToggleAudioMute,
    ForceKeyframe,
    CopyTicket,
    SaveConfig,
    Quit,
}

#[derive(Debug, Clone)]
pub enum Modal {
    None,
    NumericInput {
        target: InputTarget,
        title: &'static str,
        hint: String,
        buf: String,
        error: Option<String>,
    },
    AudioPicker {
        nodes: Vec<AudioTargetNode>,
        cursor: usize,
        selection: AudioPickerSelection,
        loading: bool,
    },
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub message: String,
    pub kind: ToastKind,
    pub expires_at: Instant,
}

#[derive(Debug, Clone)]
pub struct TelemetryState {
    pub video_kbps_history: VecDeque<u64>,
    pub actual_video_kbps: u32,
    pub actual_audio_kbps: u32,
    pub encoded_fps: u32,
    pub keyframes: u64,
    pub output_width: Option<u32>,
    pub output_height: Option<u32>,
    pub started_at: Instant,
}

impl Default for TelemetryState {
    fn default() -> Self {
        Self {
            video_kbps_history: VecDeque::with_capacity(SPARKLINE_SAMPLES),
            actual_video_kbps: 0,
            actual_audio_kbps: 0,
            encoded_fps: 0,
            keyframes: 0,
            output_width: None,
            output_height: None,
            started_at: Instant::now(),
        }
    }
}

impl TelemetryState {
    pub fn record_sample(&mut self, video_kbps: u32, audio_kbps: u32, fps: u32) {
        self.actual_video_kbps = video_kbps;
        self.actual_audio_kbps = audio_kbps;
        self.encoded_fps = fps;
        if self.video_kbps_history.len() >= SPARKLINE_SAMPLES {
            self.video_kbps_history.pop_front();
        }
        self.video_kbps_history.push_back(u64::from(video_kbps));
    }

    pub fn reset(&mut self) {
        self.video_kbps_history.clear();
        self.actual_video_kbps = 0;
        self.actual_audio_kbps = 0;
        self.encoded_fps = 0;
        self.keyframes = 0;
        self.output_width = None;
        self.output_height = None;
        self.started_at = Instant::now();
    }
}

#[derive(Debug, Clone, Default)]
pub struct LayoutHitboxes {
    pub controls_pane: Rect,
    pub viewers_pane: Rect,
    pub logs_pane: Rect,
    pub copy_ticket_rect: Rect,
    pub start_button_rect: Rect,
    pub control_rows: Vec<(ControlRow, Rect)>,
    pub codec_pills: Vec<(VideoCodec, Rect)>,
    pub rc_pills: Vec<(RateControlMode, Rect)>,
}

/// Immutable startup snapshot passed to [`TuiApp::new`].
#[derive(Clone)]
pub struct TuiInit {
    pub registry: EncoderRegistry,
    pub codec: VideoCodec,
    pub encoder_overrides: BTreeMap<String, String>,
    pub encoder_profiles: BTreeMap<String, EncoderProfile>,
    pub rate_control: RateControlMode,
    pub speed_preset: Option<u32>,
    pub qp: Option<u32>,
    pub bitrate_kbps: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub audio_selection: AudioSelection,
    pub audio_label: String,
    pub audio_bitrate_bps: u32,
    pub ticket: String,
}

impl std::fmt::Debug for TuiInit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TuiInit")
            .field("codec", &self.codec)
            .field("rate_control", &self.rate_control)
            .field("speed_preset", &self.speed_preset)
            .field("qp", &self.qp)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("max_width", &self.max_width)
            .field("max_height", &self.max_height)
            .field("fps", &self.fps)
            .field("audio_label", &self.audio_label)
            .field("audio_bitrate_bps", &self.audio_bitrate_bps)
            .field("ticket", &"[REDACTED]")
            .finish()
    }
}

pub struct TuiApp {
    pub phase: AppPhase,
    pub focus: FocusPane,
    pub selected_row: usize,
    pub controls_scroll: usize,
    pub modal: Modal,
    pub toast: Option<Toast>,

    pub ticket: String,
    pub registry: EncoderRegistry,
    pub codec: VideoCodec,
    pub encoder_overrides: BTreeMap<String, String>,
    pub encoder_profiles: BTreeMap<String, EncoderProfile>,
    pub rate_control: RateControlMode,
    pub speed_preset: Option<u32>,
    pub qp: Option<u32>,
    pub bitrate_kbps: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,

    pub audio_selection: AudioSelection,
    pub audio_label: String,
    pub audio_muted: bool,
    pub audio_bitrate_bps: u32,

    pub viewers: Vec<ViewerPathInfo>,
    pub viewers_scroll: usize,
    pub logs_collapsed: bool,
    pub logs_scroll_from_bottom: usize,
    pub last_max_logs_scroll: usize,
    pub telemetry: TelemetryState,
    pub hitboxes: LayoutHitboxes,
}

const SETUP_ROWS: [ControlRow; 11] = [
    ControlRow::Codec,
    ControlRow::Encoder,
    ControlRow::RateControl,
    ControlRow::SpeedPreset,
    ControlRow::Qp,
    ControlRow::Bitrate,
    ControlRow::Resolution,
    ControlRow::Fps,
    ControlRow::AudioSource,
    ControlRow::AudioBitrate,
    ControlRow::StartStream,
];

const RESOLUTION_PRESETS: [(u32, u32); 5] = [
    (640, 360),
    (1280, 720),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
];

const FPS_PRESETS: [u32; 5] = [30, 60, 90, 120, 144];
const BITRATE_PRESETS_KBPS: [u32; 7] = [2_000, 4_000, 6_000, 8_000, 12_000, 20_000, 40_000];
const AUDIO_BITRATE_PRESETS_KBPS: [u32; 5] = [32, 64, 96, 128, 192];

impl TuiApp {
    pub fn new(init: TuiInit) -> Self {
        let mut app = Self {
            phase: AppPhase::Setup,
            focus: FocusPane::Controls,
            selected_row: 0,
            controls_scroll: 0,
            modal: Modal::None,
            toast: None,
            ticket: init.ticket,
            registry: init.registry,
            codec: init.codec,
            encoder_overrides: init.encoder_overrides,
            encoder_profiles: init.encoder_profiles,
            rate_control: init.rate_control,
            speed_preset: init.speed_preset,
            qp: init.qp,
            bitrate_kbps: init.bitrate_kbps,
            max_width: init.max_width,
            max_height: init.max_height,
            fps: init.fps,
            audio_selection: init.audio_selection,
            audio_label: init.audio_label,
            audio_muted: false,
            audio_bitrate_bps: init.audio_bitrate_bps,
            viewers: Vec::new(),
            viewers_scroll: 0,
            logs_collapsed: false,
            logs_scroll_from_bottom: 0,
            last_max_logs_scroll: 0,
            telemetry: TelemetryState::default(),
            hitboxes: LayoutHitboxes::default(),
        };
        app.reconcile_params_with_active_encoder();
        app
    }

    pub const fn setup_rows(&self) -> &'static [ControlRow] {
        &SETUP_ROWS
    }

    pub fn active_encoder_info(&self) -> Option<&DiscoveredEncoder> {
        let pref = self
            .encoder_overrides
            .get(self.codec.config_key())
            .map(String::as_str);
        self.registry.resolve(self.codec, pref)
    }

    pub fn effective_rate_control(&self) -> RateControlMode {
        self.active_encoder_info().map_or(self.rate_control, |e| {
            e.effective_rate_control(self.rate_control)
        })
    }

    pub fn audio_disabled(&self) -> bool {
        matches!(self.audio_selection, AudioSelection::Disabled)
    }

    pub fn set_toast(&mut self, message: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            message: message.into(),
            kind,
            expires_at: Instant::now()
                .checked_add(TOAST_DURATION)
                .unwrap_or_else(Instant::now),
        });
    }

    pub fn active_toast(&self) -> Option<&Toast> {
        self.toast
            .as_ref()
            .filter(|t| Instant::now() < t.expires_at)
    }

    pub fn set_viewers(&mut self, viewers: Vec<ViewerPathInfo>) {
        self.viewers = viewers;
        let max_scroll = self.viewers.len().saturating_sub(1);
        if self.viewers_scroll > max_scroll {
            self.viewers_scroll = max_scroll;
        }
    }

    pub fn save_active_profile(&mut self) {
        if let Some(factory) = self.active_encoder_info().map(|e| e.factory_name.clone()) {
            self.encoder_profiles.insert(
                factory,
                EncoderProfile {
                    rate_control: Some(self.rate_control),
                    qp: self.qp,
                    speed_preset: self.speed_preset,
                },
            );
        }
    }

    fn reconcile_params_with_active_encoder(&mut self) {
        let Some(enc) = self.active_encoder_info().cloned() else {
            return;
        };
        self.rate_control = enc.effective_rate_control(self.rate_control);
        self.qp = enc
            .qp_spec
            .as_ref()
            .map(|s| self.qp.map_or(s.default_value, |v| v.clamp(s.min, s.max)));
        self.speed_preset = enc.speed_spec.as_ref().map(|s| {
            self.speed_preset
                .map_or(s.default_value, |v| v.clamp(s.min, s.max))
        });
    }

    pub fn load_active_profile(&mut self) {
        let Some(enc) = self.active_encoder_info().cloned() else {
            return;
        };
        if let Some(prof) = self.encoder_profiles.get(&enc.factory_name).cloned() {
            self.rate_control = prof.rate_control.unwrap_or(self.rate_control);
            self.qp = prof.qp;
            self.speed_preset = prof.speed_preset;
        } else {
            self.qp = None;
            self.speed_preset = None;
        }
        self.reconcile_params_with_active_encoder();
    }

    pub fn select_codec(&mut self, codec: VideoCodec) {
        if !self.registry.has_codec(codec) {
            self.set_toast(
                format!("No installed encoder for {}", codec.display_name()),
                ToastKind::Warn,
            );
            return;
        }
        if codec == self.codec {
            return;
        }
        self.save_active_profile();
        self.codec = codec;
        self.load_active_profile();
    }

    pub fn cycle_encoder(&mut self, forward: bool) {
        if self.registry.encoders_for(self.codec).len() <= 1 {
            return;
        }
        self.save_active_profile();
        let cur_name = self.active_encoder_info().map(|e| e.factory_name.clone());
        let list = self.registry.encoders_for(self.codec);
        let cur_idx = cur_name
            .as_deref()
            .and_then(|name| list.iter().position(|e| e.factory_name == name))
            .unwrap_or(0);
        let next_idx = if forward {
            cur_idx.saturating_add(1) % list.len()
        } else {
            cur_idx.saturating_add(list.len().saturating_sub(1)) % list.len()
        };
        let next_name = list.get(next_idx).map(|e| e.factory_name.clone());
        if let Some(factory) = next_name {
            self.encoder_overrides
                .insert(self.codec.config_key().to_string(), factory);
        }
        self.load_active_profile();
    }

    pub fn select_rate_control(&mut self, mode: RateControlMode) {
        let supported = self
            .active_encoder_info()
            .is_some_and(|e| e.supports_rate_control(mode));
        if !supported {
            self.set_toast(
                format!("{} not supported by active encoder", mode.display_name()),
                ToastKind::Warn,
            );
            return;
        }
        self.rate_control = mode;
        self.save_active_profile();
    }

    pub fn step_speed(&mut self, forward: bool) {
        let Some(spec) = self
            .active_encoder_info()
            .and_then(|e| e.speed_spec.as_ref())
        else {
            return;
        };
        let cur = self
            .speed_preset
            .unwrap_or(spec.default_value)
            .clamp(spec.min, spec.max);
        let next = if forward {
            cur.saturating_add(1).min(spec.max)
        } else {
            cur.saturating_sub(1).max(spec.min)
        };
        self.speed_preset = Some(next);
        self.save_active_profile();
    }

    pub fn step_qp(&mut self, forward: bool) {
        let Some(spec) = self.active_encoder_info().and_then(|e| e.qp_spec.as_ref()) else {
            return;
        };
        let cur = self
            .qp
            .unwrap_or(spec.default_value)
            .clamp(spec.min, spec.max);
        let next = if forward {
            cur.saturating_add(1).min(spec.max)
        } else {
            cur.saturating_sub(1).max(spec.min)
        };
        self.qp = Some(next);
        self.save_active_profile();
    }

    pub fn open_audio_picker_loading(&mut self) {
        self.modal = Modal::AudioPicker {
            nodes: Vec::new(),
            cursor: 0,
            selection: AudioPickerSelection::from_audio_selection(&self.audio_selection),
            loading: true,
        };
    }

    pub fn update_audio_picker_nodes(&mut self, nodes: Vec<AudioTargetNode>) {
        let mut outcome = RetainOutcome::Unchanged;
        if let Modal::AudioPicker {
            nodes: slot,
            cursor,
            selection,
            loading,
        } = &mut self.modal
        {
            *loading = false;
            if let AudioPickerSelection::Targets(set) = selection {
                let valid_ids: BTreeSet<String> =
                    nodes.iter().map(AudioTargetNode::pipewire_target).collect();
                outcome = set.retain(|id| valid_ids.contains(id));
                if matches!(outcome, RetainOutcome::BecameEmpty) {
                    *selection = AudioPickerSelection::Disabled;
                }
            }
            let max_cursor = nodes.len().saturating_add(1);
            if *cursor > max_cursor {
                *cursor = 0;
            }
            *slot = nodes;
        }
        match outcome {
            RetainOutcome::Unchanged => {}
            RetainOutcome::RemovedSome(removed) => {
                self.set_toast(
                    format!("{removed} selected audio target(s) disappeared and were removed"),
                    ToastKind::Warn,
                );
            }
            RetainOutcome::BecameEmpty => {
                self.set_toast(
                    "Selected audio target(s) disappeared; switched to Disabled",
                    ToastKind::Warn,
                );
            }
        }
    }

    pub fn set_audio_selection(&mut self, sel: AudioSelection, label: String) {
        self.audio_selection = sel;
        self.audio_label = label;
    }

    pub fn open_numeric_modal(&mut self, target: InputTarget) {
        let (title, hint, buf) = match target {
            InputTarget::Bitrate => (
                "Set Video Bitrate",
                "e.g. 8000, 12M, 12.5mbps (100..=2048000 kbps)".to_string(),
                format!("{}", self.bitrate_kbps),
            ),
            InputTarget::Resolution => (
                "Set Max Resolution",
                "e.g. 1920x1080 or 2560x1440".to_string(),
                format!("{}x{}", self.max_width, self.max_height),
            ),
            InputTarget::Fps => (
                "Set Max FPS",
                format!("{MIN_FPS}..={MAX_FPS}"),
                format!("{}", self.fps),
            ),
            InputTarget::Qp => {
                let Some(spec) = self.active_encoder_info().and_then(|e| e.qp_spec.as_ref()) else {
                    self.set_toast(
                        "Active encoder does not expose a QP/quality setting",
                        ToastKind::Info,
                    );
                    return;
                };
                (
                    "Set QP / Quality",
                    format!("{}..={}", spec.min, spec.max),
                    format!("{}", self.qp.unwrap_or(spec.default_value)),
                )
            }
            InputTarget::AudioBitrate => (
                "Set Opus Audio Bitrate",
                format!("{OPUS_MIN_KBPS}..={OPUS_MAX_KBPS} kbps"),
                format!("{}", self.audio_bitrate_bps / 1_000),
            ),
        };
        self.modal = Modal::NumericInput {
            target,
            title,
            hint,
            buf,
            error: None,
        };
    }

    // External `crossterm::KeyCode` has 28 variants; unmatched keys are ignored.
    #[allow(clippy::wildcard_enum_match_arm)]
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(UiCommand::Quit);
        }

        if !matches!(self.modal, Modal::None) {
            return self.handle_modal_key(key);
        }

        match self.phase {
            AppPhase::Starting => match key.code {
                KeyCode::Esc => Some(UiCommand::CancelStarting),
                KeyCode::Char('q' | 'Q') => Some(UiCommand::Quit),
                KeyCode::Char('c' | 'C') => Some(UiCommand::CopyTicket),
                _ => None,
            },
            AppPhase::Live => self.handle_live_key(key),
            AppPhase::Setup => self.handle_setup_key(key),
        }
    }

    // External `crossterm::KeyCode` has 28 variants; unmatched keys fall through.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn handle_common_pane_key(&mut self, key: KeyEvent) -> Option<Option<UiCommand>> {
        match key.code {
            KeyCode::Tab => {
                self.focus = self.focus.next();
                Some(None)
            }
            KeyCode::Char('l' | 'L') => {
                self.logs_collapsed = !self.logs_collapsed;
                Some(None)
            }
            KeyCode::Char('?') => {
                self.modal = Modal::Help;
                Some(None)
            }
            KeyCode::Char('c' | 'C') => Some(Some(UiCommand::CopyTicket)),
            KeyCode::Char('q' | 'Q') => Some(Some(UiCommand::Quit)),
            _ => None,
        }
    }

    // External `crossterm::KeyCode` has 28 variants; unmatched keys are ignored.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn handle_scroll_key(&mut self, code: KeyCode) -> bool {
        match self.focus {
            FocusPane::Controls => false,
            FocusPane::Viewers => match code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.viewers_scroll = self.viewers_scroll.saturating_sub(1);
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max_s = self.viewers.len().saturating_sub(1);
                    self.viewers_scroll = self.viewers_scroll.saturating_add(1).min(max_s);
                    true
                }
                _ => false,
            },
            FocusPane::Logs => match code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.logs_scroll_from_bottom = self
                        .logs_scroll_from_bottom
                        .saturating_add(1)
                        .min(self.last_max_logs_scroll);
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.logs_scroll_from_bottom = self.logs_scroll_from_bottom.saturating_sub(1);
                    true
                }
                KeyCode::PageUp => {
                    self.logs_scroll_from_bottom = self
                        .logs_scroll_from_bottom
                        .saturating_add(5)
                        .min(self.last_max_logs_scroll);
                    true
                }
                KeyCode::PageDown => {
                    self.logs_scroll_from_bottom = self.logs_scroll_from_bottom.saturating_sub(5);
                    true
                }
                KeyCode::End => {
                    self.logs_scroll_from_bottom = 0;
                    true
                }
                _ => false,
            },
        }
    }

    // External `crossterm::KeyCode` has 28 variants; remaining keys delegate to scrolling.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn handle_live_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if let Some(cmd) = self.handle_common_pane_key(key) {
            return cmd;
        }
        match key.code {
            KeyCode::Char('f' | 'F') => Some(UiCommand::ForceKeyframe),
            KeyCode::Char('m' | 'M') => Some(UiCommand::ToggleAudioMute),
            KeyCode::Char('x' | 'X') | KeyCode::Esc => Some(UiCommand::StopStreaming),
            other => {
                let _ = self.handle_scroll_key(other);
                None
            }
        }
    }

    // External `crossterm::KeyCode` has 28 variants; unmatched keys are ignored.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn handle_setup_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if let Some(cmd) = self.handle_common_pane_key(key) {
            return cmd;
        }
        match key.code {
            KeyCode::Char('s' | 'S') => return Some(UiCommand::StartStreaming),
            KeyCode::Char('w' | 'W') => return Some(UiCommand::SaveConfig),
            _ => {}
        }
        if self.focus != FocusPane::Controls {
            let _ = self.handle_scroll_key(key.code);
            return None;
        }

        let rows = self.setup_rows();
        let row_idx = self.selected_row.min(rows.len().saturating_sub(1));
        self.selected_row = row_idx;
        let &row = rows.get(row_idx)?;

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_row = self.selected_row.saturating_sub(1);
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected_row = self
                    .selected_row
                    .saturating_add(1)
                    .min(rows.len().saturating_sub(1));
                None
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.adjust_setup_row(row, false);
                None
            }
            KeyCode::Right => {
                self.adjust_setup_row(row, true);
                None
            }
            KeyCode::Enter => self.activate_setup_row(row),
            _ => None,
        }
    }

    fn adjust_setup_row(&mut self, row: ControlRow, forward: bool) {
        match row {
            ControlRow::Codec => {
                let supported = self.registry.supported_codecs();
                if supported.len() <= 1 {
                    return;
                }
                let cur = supported.iter().position(|&c| c == self.codec).unwrap_or(0);
                let next = if forward {
                    cur.saturating_add(1) % supported.len()
                } else {
                    cur.saturating_add(supported.len().saturating_sub(1)) % supported.len()
                };
                if let Some(&c) = supported.get(next) {
                    self.select_codec(c);
                }
            }
            ControlRow::Encoder => self.cycle_encoder(forward),
            ControlRow::RateControl => {
                let modes = self
                    .active_encoder_info()
                    .map_or(&[RateControlMode::Cbr][..], |e| {
                        e.rate_control_modes.as_slice()
                    });
                if modes.len() <= 1 {
                    return;
                }
                let cur = modes
                    .iter()
                    .position(|&m| m == self.effective_rate_control())
                    .unwrap_or(0);
                let next = if forward {
                    cur.saturating_add(1) % modes.len()
                } else {
                    cur.saturating_add(modes.len().saturating_sub(1)) % modes.len()
                };
                if let Some(&m) = modes.get(next) {
                    self.select_rate_control(m);
                }
            }
            ControlRow::SpeedPreset => self.step_speed(forward),
            ControlRow::Qp => self.step_qp(forward),
            ControlRow::Bitrate => {
                let next = step_preset(&BITRATE_PRESETS_KBPS, self.bitrate_kbps, forward);
                self.bitrate_kbps = next;
            }
            ControlRow::Resolution => {
                let cur = RESOLUTION_PRESETS
                    .iter()
                    .position(|&r| r == (self.max_width, self.max_height))
                    .unwrap_or(2);
                let next = if forward {
                    cur.saturating_add(1)
                        .min(RESOLUTION_PRESETS.len().saturating_sub(1))
                } else {
                    cur.saturating_sub(1)
                };
                if let Some(&(w, h)) = RESOLUTION_PRESETS.get(next) {
                    self.max_width = w;
                    self.max_height = h;
                }
            }
            ControlRow::Fps => {
                self.fps = step_preset(&FPS_PRESETS, self.fps, forward);
            }
            ControlRow::AudioSource => {}
            ControlRow::AudioBitrate => {
                let cur_kbps = self.audio_bitrate_bps / 1_000;
                let next = step_preset(&AUDIO_BITRATE_PRESETS_KBPS, cur_kbps, forward);
                self.audio_bitrate_bps = next.saturating_mul(1_000);
            }
            ControlRow::StartStream => {}
        }
    }

    fn activate_setup_row(&mut self, row: ControlRow) -> Option<UiCommand> {
        match row {
            ControlRow::StartStream => Some(UiCommand::StartStreaming),
            ControlRow::Bitrate => {
                self.open_numeric_modal(InputTarget::Bitrate);
                None
            }
            ControlRow::Resolution => {
                self.open_numeric_modal(InputTarget::Resolution);
                None
            }
            ControlRow::Fps => {
                self.open_numeric_modal(InputTarget::Fps);
                None
            }
            ControlRow::Qp => {
                self.open_numeric_modal(InputTarget::Qp);
                None
            }
            ControlRow::AudioBitrate => {
                self.open_numeric_modal(InputTarget::AudioBitrate);
                None
            }
            ControlRow::AudioSource => {
                self.open_audio_picker_loading();
                Some(UiCommand::RefreshAudioNodes)
            }
            ControlRow::Codec
            | ControlRow::Encoder
            | ControlRow::RateControl
            | ControlRow::SpeedPreset => {
                self.adjust_setup_row(row, true);
                None
            }
        }
    }

    // External `crossterm::KeyCode` has 28 variants; unmatched keys are ignored.
    #[allow(clippy::wildcard_enum_match_arm)]
    fn handle_modal_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        match &mut self.modal {
            Modal::None => None,
            Modal::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('q' | 'Q' | '?') | KeyCode::Enter
                ) {
                    self.modal = Modal::None;
                }
                None
            }
            Modal::NumericInput {
                target,
                buf,
                error,
                title: _,
                hint: _,
            } => {
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::ALT)
                {
                    return None;
                }
                match key.code {
                    KeyCode::Esc => {
                        self.modal = Modal::None;
                        None
                    }
                    KeyCode::Backspace => {
                        buf.pop();
                        *error = None;
                        None
                    }
                    KeyCode::Char(c) => {
                        if !c.is_control()
                            && !super::log_layer::is_bidi_control(c)
                            && buf.chars().count() < 32
                        {
                            buf.push(c);
                            *error = None;
                        }
                        None
                    }
                    KeyCode::Enter => {
                        let t = *target;
                        let raw = buf.clone();
                        self.commit_numeric_input(t, &raw);
                        None
                    }
                    _ => None,
                }
            }
            Modal::AudioPicker {
                nodes,
                cursor,
                selection,
                loading,
            } => match key.code {
                KeyCode::Esc => {
                    self.modal = Modal::None;
                    None
                }
                KeyCode::Char('q' | 'Q') => {
                    self.modal = Modal::None;
                    None
                }
                _ if *loading => None,
                KeyCode::Char('r' | 'R') => {
                    *loading = true;
                    Some(UiCommand::RefreshAudioNodes)
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *cursor = cursor.saturating_sub(1);
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let max_c = nodes.len().saturating_add(1);
                    *cursor = cursor.saturating_add(1).min(max_c);
                    None
                }
                KeyCode::Char(' ') => {
                    if *cursor == 0 {
                        *selection = AudioPickerSelection::Disabled;
                    } else if *cursor == 1 {
                        *selection = AudioPickerSelection::DefaultSink;
                    } else if let Some(node) = nodes.get(*cursor - 2) {
                        let id = node.pipewire_target();
                        match selection {
                            AudioPickerSelection::Targets(set) => {
                                if !set.toggle(id) {
                                    *selection = AudioPickerSelection::Disabled;
                                }
                            }
                            AudioPickerSelection::Disabled | AudioPickerSelection::DefaultSink => {
                                *selection =
                                    AudioPickerSelection::Targets(NonEmptyTargets::singleton(id));
                            }
                        }
                    }
                    None
                }
                KeyCode::Enter => {
                    let chosen = selection.to_audio_selection(nodes);
                    self.modal = Modal::None;
                    Some(UiCommand::ApplyAudioSelection(chosen))
                }
                _ => None,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn commit_numeric_input_for_test(&mut self, target: InputTarget, raw: &str) {
        self.commit_numeric_input(target, raw);
    }

    fn commit_numeric_input(&mut self, target: InputTarget, raw: &str) {
        let res: Result<(), String> = match target {
            InputTarget::Bitrate => parse_bitrate_kbps(raw).map(|v| {
                self.bitrate_kbps = v;
            }),
            InputTarget::Resolution => parse_resolution(raw).map(|(w, h)| {
                self.max_width = w;
                self.max_height = h;
            }),
            InputTarget::Fps => parse_fps(raw).map(|v| {
                self.fps = v;
            }),
            InputTarget::Qp => {
                let Some(spec) = self.active_encoder_info().and_then(|e| e.qp_spec.as_ref()) else {
                    self.modal = Modal::None;
                    self.set_toast(
                        "QP/Quality not supported by active encoder",
                        ToastKind::Warn,
                    );
                    return;
                };
                let (min, max) = (spec.min, spec.max);
                parse_qp(raw, min, max).map(|v| {
                    self.qp = Some(v);
                    self.save_active_profile();
                })
            }
            InputTarget::AudioBitrate => parse_audio_bitrate_kbps(raw).map(|kbps| {
                self.audio_bitrate_bps = kbps.saturating_mul(1_000);
            }),
        };
        match res {
            Ok(()) => self.modal = Modal::None,
            Err(err_msg) => {
                if let Modal::NumericInput { error, .. } = &mut self.modal {
                    *error = Some(err_msg);
                }
            }
        }
    }

    pub fn handle_mouse(&mut self, ev: MouseEvent) -> Option<UiCommand> {
        if !matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
            return None;
        }
        if !matches!(self.modal, Modal::None) {
            return None;
        }
        let pos = Position::new(ev.column, ev.row);
        if self.hitboxes.copy_ticket_rect.contains(pos) {
            return Some(UiCommand::CopyTicket);
        }
        if self.hitboxes.viewers_pane.contains(pos) {
            self.focus = FocusPane::Viewers;
            return None;
        }
        if self.hitboxes.logs_pane.contains(pos) {
            self.focus = FocusPane::Logs;
            return None;
        }
        if self.phase != AppPhase::Setup {
            return None;
        }
        if self.hitboxes.start_button_rect.contains(pos) {
            return Some(UiCommand::StartStreaming);
        }
        for &(codec, rect) in &self.hitboxes.codec_pills {
            if rect.contains(pos) {
                self.select_codec(codec);
                return None;
            }
        }
        for &(rc, rect) in &self.hitboxes.rc_pills {
            if rect.contains(pos) {
                self.select_rate_control(rc);
                return None;
            }
        }
        if self.hitboxes.controls_pane.contains(pos) {
            self.focus = FocusPane::Controls;
            for &(row, rect) in &self.hitboxes.control_rows {
                if rect.contains(pos)
                    && let Some(idx) = self.setup_rows().iter().position(|&r| r == row)
                {
                    self.selected_row = idx;
                    return self.activate_setup_row(row);
                }
            }
        }
        None
    }
}

fn step_preset(presets: &[u32], current: u32, forward: bool) -> u32 {
    if presets.is_empty() {
        return current;
    }
    if forward {
        presets
            .iter()
            .copied()
            .find(|&p| p > current)
            .unwrap_or_else(|| presets.last().copied().unwrap_or(current))
    } else {
        presets
            .iter()
            .rev()
            .copied()
            .find(|&p| p < current)
            .unwrap_or_else(|| presets.first().copied().unwrap_or(current))
    }
}

pub fn parse_bitrate_kbps(raw: &str) -> Result<u32, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("Enter a bitrate value".into());
    }
    let (num_str, is_mbps) = if let Some(n) = s.strip_suffix("mbps") {
        (n.trim(), true)
    } else if let Some(n) = s.strip_suffix('m') {
        (n.trim(), true)
    } else if let Some(n) = s.strip_suffix("kbps") {
        (n.trim(), false)
    } else if let Some(n) = s.strip_suffix('k') {
        (n.trim(), false)
    } else {
        (s.as_str(), false)
    };
    let val: f64 = num_str
        .parse()
        .map_err(|_| format!("Invalid bitrate '{raw}'"))?;
    if !val.is_finite() || val <= 0.0 {
        return Err("Bitrate must be positive".into());
    }
    let kbps_f = if is_mbps { val * 1_000.0 } else { val };
    let formatted = format!("{kbps_f:.0}");
    let kbps: u32 = formatted
        .parse()
        .map_err(|_| "Bitrate out of range".to_string())?;
    if !(MIN_VIDEO_BITRATE_KBPS..=MAX_VIDEO_BITRATE_KBPS).contains(&kbps) {
        return Err(format!(
            "Must be in {MIN_VIDEO_BITRATE_KBPS}..={MAX_VIDEO_BITRATE_KBPS} kbps"
        ));
    }
    Ok(kbps)
}

pub fn parse_audio_bitrate_kbps(raw: &str) -> Result<u32, String> {
    let s = raw.trim().to_ascii_lowercase();
    let num_str = if let Some(n) = s.strip_suffix("kbps") {
        n.trim()
    } else if let Some(n) = s.strip_suffix('k') {
        n.trim()
    } else {
        s.as_str()
    };
    let val: u32 = num_str
        .parse()
        .map_err(|_| format!("Invalid audio bitrate '{raw}'"))?;
    if !(OPUS_MIN_KBPS..=OPUS_MAX_KBPS).contains(&val) {
        return Err(format!("Must be in {OPUS_MIN_KBPS}..={OPUS_MAX_KBPS} kbps"));
    }
    Ok(val)
}

pub fn parse_resolution(raw: &str) -> Result<(u32, u32), String> {
    let s = raw.trim().to_ascii_lowercase();
    let (w_str, h_str) = s
        .split_once('x')
        .ok_or_else(|| "Format must be WIDTHxHEIGHT (e.g. 1920x1080)".to_string())?;
    let w: u32 = w_str
        .trim()
        .parse()
        .map_err(|_| "Invalid width".to_string())?;
    let h: u32 = h_str
        .trim()
        .parse()
        .map_err(|_| "Invalid height".to_string())?;
    if w < MIN_DIM || h < MIN_DIM || w > MAX_AV1_WIDTH || h > MAX_AV1_HEIGHT {
        return Err(format!(
            "Dimensions must be in {MIN_DIM}x{MIN_DIM}..={MAX_AV1_WIDTH}x{MAX_AV1_HEIGHT}"
        ));
    }
    Ok((w, h))
}

pub fn parse_fps(raw: &str) -> Result<u32, String> {
    let val: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("Invalid FPS '{raw}'"))?;
    if !(MIN_FPS..=MAX_FPS).contains(&val) {
        return Err(format!("FPS must be in {MIN_FPS}..={MAX_FPS}"));
    }
    Ok(val)
}

pub fn parse_qp(raw: &str, min: u32, max: u32) -> Result<u32, String> {
    let val: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("Invalid QP '{raw}'"))?;
    if !(min..=max).contains(&val) {
        return Err(format!("QP must be in {min}..={max}"));
    }
    Ok(val)
}
