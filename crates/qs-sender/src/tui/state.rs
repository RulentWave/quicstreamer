use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use qs_proto::{BitrateMode, CodecAvailability, VideoCodec, codec_availability};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use crate::audio_pw::{AudioSelection, AudioTargetNode};
use crate::config::{
    MAX_AUDIO_BITRATE_BPS, MAX_AV1_HEIGHT, MAX_AV1_WIDTH, MAX_FPS, MAX_VIDEO_BITRATE_KBPS,
    MIN_AUDIO_BITRATE_BPS, MIN_DIM, MIN_FPS, MIN_VIDEO_BITRATE_KBPS, RateControlMode,
};
use crate::encoder::{DiscoveredEncoder, EncoderRegistry};
use crate::server::ViewerPathInfo;

pub const SPARKLINE_SAMPLES: usize = 60;
pub const OPUS_MIN_KBPS: u32 = MIN_AUDIO_BITRATE_BPS / 1_000;
pub const OPUS_MAX_KBPS: u32 = MAX_AUDIO_BITRATE_BPS / 1_000;
const TOAST_DURATION: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppPhase {
    StartupAudioPicker,
    StartupPortalWait,
    Dashboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Controls,
    Viewers,
    Logs,
}

impl FocusPane {
    pub fn next(self) -> Self {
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
    BitrateMode,
    BitrateTarget,
    AbrMin,
    AbrMax,
    Resolution,
    Fps,
    AudioSource,
    AudioBitrate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputTarget {
    FixedBitrate,
    AbrMin,
    AbrMax,
    Resolution,
    Fps,
    Qp,
    AudioBitrate,
}

/// Non-empty set of PipeWire target IDs so `AudioPickerSelection::Targets` can
/// never represent an ambiguous empty selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonEmptyTargets(BTreeSet<String>);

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

    pub fn retain(&mut self, f: impl FnMut(&String) -> bool) -> bool {
        self.0.retain(f);
        !self.0.is_empty()
    }

    pub fn as_set(&self) -> &BTreeSet<String> {
        &self.0
    }
}

/// Identity-keyed selection inside `Modal::AudioPicker` so refreshes never lose
/// checked PipeWire nodes or silently disable audio when indices shift.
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
                    .map(Self::Targets)
                    .unwrap_or(Self::Disabled)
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
                    AudioSelection::DefaultSinkMonitor
                } else {
                    AudioSelection::from_nodes(&chosen)
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum UiCommand {
    StartupAudioSelected(AudioSelection),
    RefreshAudioNodes,
    SelectCodec(VideoCodec),
    SelectEncoder(Option<String>),
    SelectRateControl(RateControlMode),
    SetSpeedPreset(u32),
    SetQp(u32),
    SetBitrateMode(BitrateMode),
    SetFixedBitrate(u32),
    SetAbrBounds { min_kbps: u32, max_kbps: u32 },
    SetResolution { max_width: u32, max_height: u32 },
    SetFps(u32),
    ApplyAudioSelection(AudioSelection),
    ToggleAudioMute,
    SetAudioBitrateBps(u32),
    ForceKeyframe,
    CopyTicket,
    SaveConfig,
    RepickScreen,
    CancelRepick,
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
        startup: bool,
    },
    RepickPortalWait,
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
    pub capture_width: Option<u32>,
    pub capture_height: Option<u32>,
    pub output_width: Option<u32>,
    pub output_height: Option<u32>,
    pub started_at: Instant,
    pub rebuilding: bool,
}

impl Default for TelemetryState {
    fn default() -> Self {
        Self {
            video_kbps_history: VecDeque::with_capacity(SPARKLINE_SAMPLES),
            actual_video_kbps: 0,
            actual_audio_kbps: 0,
            encoded_fps: 0,
            keyframes: 0,
            capture_width: None,
            capture_height: None,
            output_width: None,
            output_height: None,
            started_at: Instant::now(),
            rebuilding: false,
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

    pub fn uptime_str(&self) -> String {
        let secs = self.started_at.elapsed().as_secs();
        let h = secs / 3_600;
        let m = (secs % 3_600) / 60;
        let s = secs % 60;
        if h > 0 {
            format!("{h:02}:{m:02}:{s:02}")
        } else {
            format!("{m:02}:{s:02}")
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LayoutHitboxes {
    pub controls_pane: Rect,
    pub viewers_pane: Rect,
    pub logs_pane: Rect,
    pub copy_ticket_rect: Rect,
    pub control_rows: Vec<(ControlRow, Rect)>,
    pub codec_pills: Vec<(VideoCodec, Rect)>,
    pub rc_pills: Vec<(RateControlMode, Rect)>,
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
    pub preferred_codec: VideoCodec,
    pub active_codec: VideoCodec,
    pub force_codec: Option<VideoCodec>,
    pub encoder_overrides: BTreeMap<String, String>,
    pub active_encoder: Option<DiscoveredEncoder>,
    pub rate_control: RateControlMode,
    pub speed_preset: Option<u32>,
    pub qp: Option<u32>,

    pub bitrate_mode: BitrateMode,
    pub current_target_kbps: u32,
    pub fixed_bitrate_kbps: u32,
    pub abr_min_kbps: u32,
    pub abr_max_kbps: u32,

    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,

    pub audio_label: String,
    pub audio_muted: bool,
    pub audio_bitrate_bps: u32,
    pub audio_disabled: bool,
    pub active_audio_selection: AudioPickerSelection,

    pub viewers: Vec<ViewerPathInfo>,
    pub viewers_scroll: usize,
    pub logs_collapsed: bool,
    pub logs_scroll_from_bottom: usize,
    pub last_max_logs_scroll: usize,
    pub telemetry: TelemetryState,
    pub hitboxes: LayoutHitboxes,
}

impl TuiApp {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        phase: AppPhase,
        registry: EncoderRegistry,
        preferred_codec: VideoCodec,
        encoder_overrides: BTreeMap<String, String>,
        rate_control: RateControlMode,
        speed_preset: Option<u32>,
        qp: Option<u32>,
        bitrate_mode: BitrateMode,
        current_target_kbps: u32,
        fixed_bitrate_kbps: u32,
        abr_min_kbps: u32,
        abr_max_kbps: u32,
        max_width: u32,
        max_height: u32,
        fps: u32,
        audio_label: String,
        audio_bitrate_bps: u32,
        audio_disabled: bool,
    ) -> Self {
        let active_encoder = registry
            .resolve(
                preferred_codec,
                encoder_overrides
                    .get(preferred_codec.config_key())
                    .map(String::as_str),
            )
            .cloned();
        let active_audio_selection = if audio_disabled {
            AudioPickerSelection::Disabled
        } else {
            AudioPickerSelection::DefaultSink
        };
        Self {
            phase,
            focus: FocusPane::Controls,
            selected_row: 0,
            controls_scroll: 0,
            modal: Modal::None,
            toast: None,
            ticket: String::new(),
            registry,
            preferred_codec,
            active_codec: preferred_codec,
            force_codec: None,
            encoder_overrides,
            active_encoder,
            rate_control,
            speed_preset,
            qp,
            bitrate_mode,
            current_target_kbps,
            fixed_bitrate_kbps,
            abr_min_kbps,
            abr_max_kbps,
            max_width,
            max_height,
            fps,
            audio_label,
            audio_muted: false,
            audio_bitrate_bps,
            audio_disabled,
            active_audio_selection,
            viewers: Vec::new(),
            viewers_scroll: 0,
            logs_collapsed: false,
            logs_scroll_from_bottom: 0,
            last_max_logs_scroll: 0,
            telemetry: TelemetryState::default(),
            hitboxes: LayoutHitboxes::default(),
        }
    }

    pub fn visible_rows(&self) -> Vec<ControlRow> {
        let mut rows = vec![
            ControlRow::Codec,
            ControlRow::Encoder,
            ControlRow::RateControl,
            ControlRow::SpeedPreset,
            ControlRow::Qp,
            ControlRow::BitrateMode,
        ];
        match self.bitrate_mode {
            BitrateMode::Fixed => rows.push(ControlRow::BitrateTarget),
            BitrateMode::Abr => {
                rows.push(ControlRow::AbrMin);
                rows.push(ControlRow::AbrMax);
            }
        }
        rows.extend([
            ControlRow::Resolution,
            ControlRow::Fps,
            ControlRow::AudioSource,
            ControlRow::AudioBitrate,
        ]);
        rows
    }

    pub fn current_row(&self) -> ControlRow {
        let rows = self.visible_rows();
        let idx = self.selected_row.min(rows.len().saturating_sub(1));
        rows[idx]
    }

    pub fn clamp_selection(&mut self) {
        let len = self.visible_rows().len();
        if len > 0 && self.selected_row >= len {
            self.selected_row = len - 1;
        }
    }

    pub fn set_bitrate_mode(&mut self, mode: BitrateMode) {
        self.bitrate_mode = mode;
        self.clamp_selection();
    }

    pub fn set_viewers(&mut self, viewers: Vec<ViewerPathInfo>) {
        self.viewers = viewers;
        let max_scroll = self.viewers.len().saturating_sub(1);
        if self.viewers_scroll > max_scroll {
            self.viewers_scroll = max_scroll;
        }
    }

    pub fn set_toast(&mut self, msg: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast {
            message: msg.into(),
            kind,
            expires_at: Instant::now() + TOAST_DURATION,
        });
    }

    pub fn active_toast(&self) -> Option<&Toast> {
        self.toast
            .as_ref()
            .filter(|t| Instant::now() < t.expires_at)
    }

    pub fn codec_availability(&self, codec: VideoCodec) -> CodecAvailability {
        codec_availability(
            codec,
            self.registry.has_codec(codec),
            self.viewers.iter().map(|v| v.supported_video.as_slice()),
        )
    }

    pub fn unavailable_codec_reason(&self, codec: VideoCodec) -> Option<String> {
        match self.codec_availability(codec) {
            CodecAvailability::Available => None,
            CodecAvailability::NoHostEncoder => {
                Some(format!("{}: no host encoder", codec.display_name()))
            }
            CodecAvailability::ViewerUnsupported { supported, total } => Some(format!(
                "{}: {supported}/{total} viewers",
                codec.display_name()
            )),
        }
    }

    pub fn open_audio_picker_loading(&mut self, startup: bool) {
        self.modal = Modal::AudioPicker {
            nodes: Vec::new(),
            cursor: 1,
            selection: self.active_audio_selection.clone(),
            loading: true,
            startup,
        };
    }

    pub fn open_audio_picker(
        &mut self,
        nodes: Vec<AudioTargetNode>,
        default_opts: &[usize],
        startup: bool,
    ) {
        let mut target_set = BTreeSet::new();
        let mut has_disabled = false;
        let mut has_default = false;
        for &idx in default_opts {
            match idx {
                0 => has_disabled = true,
                1 => has_default = true,
                n if n >= 2 => {
                    if let Some(node) = nodes.get(n - 2) {
                        target_set.insert(node.pipewire_target());
                    }
                }
                _ => {}
            }
        }
        let selection = if let Some(targets) = NonEmptyTargets::try_new(target_set) {
            AudioPickerSelection::Targets(targets)
        } else if has_default {
            AudioPickerSelection::DefaultSink
        } else if has_disabled {
            AudioPickerSelection::Disabled
        } else {
            AudioPickerSelection::DefaultSink
        };
        let cursor = match &selection {
            AudioPickerSelection::Disabled => 0,
            AudioPickerSelection::DefaultSink => 1,
            AudioPickerSelection::Targets(set) => nodes
                .iter()
                .position(|n| set.contains(&n.pipewire_target()))
                .map(|i| i + 2)
                .unwrap_or(1),
        };
        self.modal = Modal::AudioPicker {
            nodes,
            cursor,
            selection,
            loading: false,
            startup,
        };
    }

    pub fn update_audio_picker_nodes(&mut self, nodes: Vec<AudioTargetNode>) {
        if let Modal::AudioPicker {
            nodes: cur_nodes,
            cursor,
            selection,
            loading,
            ..
        } = &mut self.modal
        {
            if let AudioPickerSelection::Targets(set) = selection {
                let valid: BTreeSet<String> = nodes.iter().map(|n| n.pipewire_target()).collect();
                if !set.retain(|id| valid.contains(id)) {
                    *selection = AudioPickerSelection::DefaultSink;
                }
            }
            let total = nodes.len() + 2;
            *cur_nodes = nodes;
            *cursor = match selection {
                AudioPickerSelection::Disabled => 0,
                AudioPickerSelection::DefaultSink => 1,
                AudioPickerSelection::Targets(set) => cur_nodes
                    .iter()
                    .position(|n| set.contains(&n.pipewire_target()))
                    .map(|i| i + 2)
                    .unwrap_or(0),
            }
            .min(total.saturating_sub(1));
            *loading = false;
        }
    }

    pub fn active_encoder_info(&self) -> Option<&DiscoveredEncoder> {
        self.active_encoder.as_ref().or_else(|| {
            self.registry.resolve(
                self.active_codec,
                self.encoder_overrides
                    .get(self.active_codec.config_key())
                    .map(String::as_str),
            )
        })
    }

    pub fn effective_rate_control(&self) -> RateControlMode {
        self.active_encoder_info()
            .map(|e| e.effective_rate_control(self.rate_control))
            .unwrap_or(self.rate_control)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(UiCommand::Quit);
        }

        // Modal key handling takes priority.
        if !matches!(self.modal, Modal::None) {
            return self.handle_modal_key(key);
        }

        if self.phase == AppPhase::StartupPortalWait {
            return match key.code {
                KeyCode::Char('q' | 'Q') | KeyCode::Esc => Some(UiCommand::Quit),
                _ => None,
            };
        }

        // Global dashboard hotkeys (never shadow j/k navigation in any pane).
        match key.code {
            KeyCode::Char('q' | 'Q') => return Some(UiCommand::Quit),
            KeyCode::Char('?') => {
                self.modal = Modal::Help;
                return None;
            }
            KeyCode::Tab => {
                self.focus = self.focus.next();
                return None;
            }
            KeyCode::Char('l' | 'L') => {
                self.logs_collapsed = !self.logs_collapsed;
                return None;
            }
            KeyCode::Char('f' | 'F') => return Some(UiCommand::ForceKeyframe),
            KeyCode::Char('c' | 'C') => return Some(UiCommand::CopyTicket),
            KeyCode::Char('s' | 'S') => return Some(UiCommand::SaveConfig),
            KeyCode::Char('m' | 'M') => return Some(UiCommand::ToggleAudioMute),
            KeyCode::Char('a' | 'A') => {
                self.open_audio_picker_loading(false);
                return Some(UiCommand::RefreshAudioNodes);
            }
            KeyCode::Char('r' | 'R') => {
                self.modal = Modal::RepickPortalWait;
                return Some(UiCommand::RepickScreen);
            }
            _ => {}
        }

        match self.focus {
            FocusPane::Controls => self.handle_controls_key(key),
            FocusPane::Viewers => self.handle_viewers_key(key),
            FocusPane::Logs => self.handle_logs_key(key),
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        match &mut self.modal {
            Modal::None => None,
            Modal::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?' | 'q' | 'Q')
                ) {
                    self.modal = Modal::None;
                }
                None
            }
            Modal::RepickPortalWait => {
                if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'Q')) {
                    self.modal = Modal::None;
                    return Some(UiCommand::CancelRepick);
                }
                None
            }
            Modal::NumericInput {
                target, buf, error, ..
            } => {
                let target = *target;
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
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                            && (c.is_ascii_alphanumeric() || matches!(c, '.' | 'x' | 'X' | ' '))
                        {
                            buf.push(c);
                            *error = None;
                        }
                        None
                    }
                    KeyCode::Enter => {
                        let raw = buf.trim().to_string();
                        let res = self.parse_and_commit_input(target, &raw);
                        match res {
                            Ok(cmd) => {
                                self.modal = Modal::None;
                                cmd
                            }
                            Err(msg) => {
                                if let Modal::NumericInput { error, .. } = &mut self.modal {
                                    *error = Some(msg);
                                }
                                None
                            }
                        }
                    }
                    _ => None,
                }
            }
            Modal::AudioPicker {
                nodes,
                cursor,
                selection,
                loading,
                startup,
            } => {
                let is_startup = *startup;
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q' | 'Q') => {
                        if is_startup {
                            Some(UiCommand::Quit)
                        } else {
                            self.modal = Modal::None;
                            None
                        }
                    }
                    _ if *loading => None,
                    KeyCode::Up | KeyCode::Char('k' | 'K') => {
                        let total = nodes.len() + 2;
                        *cursor = if *cursor == 0 { total - 1 } else { *cursor - 1 };
                        None
                    }
                    KeyCode::Down | KeyCode::Char('j' | 'J') => {
                        let total = nodes.len() + 2;
                        *cursor = (*cursor + 1) % total;
                        None
                    }
                    KeyCode::Char(' ') => {
                        match *cursor {
                            0 => *selection = AudioPickerSelection::Disabled,
                            1 => *selection = AudioPickerSelection::DefaultSink,
                            n => {
                                if let Some(node) = nodes.get(n - 2) {
                                    let key = node.pipewire_target();
                                    match selection {
                                        AudioPickerSelection::Targets(set) => {
                                            if !set.toggle(key) {
                                                *selection = AudioPickerSelection::Disabled;
                                            }
                                        }
                                        _ => {
                                            *selection = AudioPickerSelection::Targets(
                                                NonEmptyTargets::singleton(key),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        None
                    }
                    KeyCode::Char('a' | 'A') => {
                        if let Some(all_keys) = NonEmptyTargets::try_new(
                            nodes.iter().map(|n| n.pipewire_target()).collect(),
                        ) {
                            let all_selected = matches!(selection, AudioPickerSelection::Targets(set) if set.as_set() == all_keys.as_set());
                            if all_selected {
                                *selection = AudioPickerSelection::Disabled;
                            } else {
                                *selection = AudioPickerSelection::Targets(all_keys);
                            }
                        }
                        None
                    }
                    KeyCode::Char('r' | 'R') => {
                        *loading = true;
                        Some(UiCommand::RefreshAudioNodes)
                    }
                    KeyCode::Enter => {
                        let sel = selection.to_audio_selection(nodes);
                        self.modal = Modal::None;
                        if is_startup {
                            Some(UiCommand::StartupAudioSelected(sel))
                        } else {
                            Some(UiCommand::ApplyAudioSelection(sel))
                        }
                    }
                    _ => None,
                }
            }
        }
    }

    fn handle_controls_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        let rows = self.visible_rows();
        let len = rows.len();
        let coarse = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected_row = if self.selected_row == 0 {
                    len - 1
                } else {
                    self.selected_row - 1
                };
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected_row = (self.selected_row + 1) % len;
                None
            }
            KeyCode::Left | KeyCode::Char('-' | '[') => self.adjust_current_row(-1, coarse),
            KeyCode::Right | KeyCode::Char('=' | '+' | ']') => self.adjust_current_row(1, coarse),
            KeyCode::Enter | KeyCode::Char(' ') => self.activate_current_row(),
            _ => None,
        }
    }

    fn handle_viewers_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.viewers_scroll = self.viewers_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if self.viewers_scroll + 1 < self.viewers.len() => {
                self.viewers_scroll += 1;
            }
            _ => {}
        }
        None
    }

    fn handle_logs_key(&mut self, key: KeyEvent) -> Option<UiCommand> {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.logs_scroll_from_bottom = self
                    .logs_scroll_from_bottom
                    .saturating_add(1)
                    .min(self.last_max_logs_scroll);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.logs_scroll_from_bottom = self.logs_scroll_from_bottom.saturating_sub(1);
            }
            KeyCode::PageUp => {
                self.logs_scroll_from_bottom = self
                    .logs_scroll_from_bottom
                    .saturating_add(10)
                    .min(self.last_max_logs_scroll);
            }
            KeyCode::PageDown => {
                self.logs_scroll_from_bottom = self.logs_scroll_from_bottom.saturating_sub(10);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.logs_scroll_from_bottom = 0;
            }
            _ => {}
        }
        None
    }

    pub fn try_select_codec(&mut self, codec: VideoCodec) -> Option<UiCommand> {
        match self.codec_availability(codec) {
            CodecAvailability::Available => Some(UiCommand::SelectCodec(codec)),
            CodecAvailability::NoHostEncoder => {
                self.set_toast(
                    format!(
                        "{} unavailable: no host encoder installed",
                        codec.display_name()
                    ),
                    ToastKind::Warn,
                );
                None
            }
            CodecAvailability::ViewerUnsupported { supported, total } => {
                self.set_toast(
                    format!(
                        "{} unavailable: only {supported}/{total} viewer(s) support it",
                        codec.display_name()
                    ),
                    ToastKind::Warn,
                );
                None
            }
        }
    }

    fn adjust_current_row(&mut self, dir: i32, coarse: bool) -> Option<UiCommand> {
        let row = self.current_row();
        match row {
            ControlRow::Codec => {
                let all = VideoCodec::ALL;
                let cur_idx = all
                    .iter()
                    .position(|&c| c == self.preferred_codec)
                    .unwrap_or(0);
                for step in 1..=all.len() {
                    let next_idx = (cur_idx as isize + (dir as isize) * (step as isize))
                        .rem_euclid(all.len() as isize) as usize;
                    let candidate = all[next_idx];
                    if self.codec_availability(candidate) == CodecAvailability::Available {
                        if candidate != self.preferred_codec {
                            return Some(UiCommand::SelectCodec(candidate));
                        }
                        break;
                    }
                }
                self.set_toast(
                    "No other codec supported by host and all viewers",
                    ToastKind::Warn,
                );
                None
            }
            ControlRow::Encoder => {
                let list = self.registry.encoders_for(self.active_codec);
                if list.is_empty() {
                    return None;
                }
                let cur_opt = self
                    .encoder_overrides
                    .get(self.active_codec.config_key())
                    .map(String::as_str);
                let cur_idx = match cur_opt {
                    None => 0usize,
                    Some(f) => list
                        .iter()
                        .position(|e| e.factory_name == f)
                        .map(|i| i + 1)
                        .unwrap_or(0),
                };
                let total = list.len() + 1;
                let next_idx =
                    (cur_idx as isize + dir as isize).rem_euclid(total as isize) as usize;
                let chosen = if next_idx == 0 {
                    None
                } else {
                    Some(list[next_idx - 1].factory_name.clone())
                };
                Some(UiCommand::SelectEncoder(chosen))
            }
            ControlRow::RateControl => {
                let enc = self.active_encoder_info()?;
                if enc.rate_control_modes.len() <= 1 {
                    return None;
                }
                let modes = enc.rate_control_modes.clone();
                let cur_rc = self.effective_rate_control();
                let cur_idx = modes.iter().position(|&m| m == cur_rc).unwrap_or(0);
                let next_idx =
                    (cur_idx as isize + dir as isize).rem_euclid(modes.len() as isize) as usize;
                Some(UiCommand::SelectRateControl(modes[next_idx]))
            }
            ControlRow::SpeedPreset => {
                let spec = self
                    .active_encoder_info()
                    .and_then(|e| e.speed_spec.clone())?;
                let cur = self.speed_preset.unwrap_or(spec.default_value);
                let next = (cur as i64 + dir as i64).clamp(spec.min as i64, spec.max as i64) as u32;
                if next != cur {
                    Some(UiCommand::SetSpeedPreset(next))
                } else {
                    None
                }
            }
            ControlRow::Qp => {
                let rc = self.effective_rate_control();
                if !rc.uses_qp() {
                    self.set_toast("QP only applies in CQP or QVBR mode", ToastKind::Info);
                    return None;
                }
                let spec = self.active_encoder_info().and_then(|e| e.qp_spec.clone())?;
                let step = if coarse { 5 } else { 1 };
                let cur = self.qp.unwrap_or(spec.default_value);
                let next =
                    (cur as i64 + dir as i64 * step).clamp(spec.min as i64, spec.max as i64) as u32;
                if next != cur {
                    Some(UiCommand::SetQp(next))
                } else {
                    None
                }
            }
            ControlRow::BitrateMode => {
                let next = match self.bitrate_mode {
                    BitrateMode::Abr => BitrateMode::Fixed,
                    BitrateMode::Fixed => BitrateMode::Abr,
                };
                Some(UiCommand::SetBitrateMode(next))
            }
            ControlRow::BitrateTarget => {
                let step = if coarse { 2_000 } else { 500 };
                let next = (self.fixed_bitrate_kbps as i64 + dir as i64 * step)
                    .clamp(MIN_VIDEO_BITRATE_KBPS as i64, MAX_VIDEO_BITRATE_KBPS as i64)
                    as u32;
                Some(UiCommand::SetFixedBitrate(next))
            }
            ControlRow::AbrMin => {
                let step = if coarse { 1_000 } else { 250 };
                let next_min = (self.abr_min_kbps as i64 + dir as i64 * step)
                    .clamp(MIN_VIDEO_BITRATE_KBPS as i64, self.abr_max_kbps as i64)
                    as u32;
                Some(UiCommand::SetAbrBounds {
                    min_kbps: next_min,
                    max_kbps: self.abr_max_kbps,
                })
            }
            ControlRow::AbrMax => {
                let step = if coarse { 2_000 } else { 500 };
                let next_max = (self.abr_max_kbps as i64 + dir as i64 * step)
                    .clamp(self.abr_min_kbps as i64, MAX_VIDEO_BITRATE_KBPS as i64)
                    as u32;
                Some(UiCommand::SetAbrBounds {
                    min_kbps: self.abr_min_kbps,
                    max_kbps: next_max,
                })
            }
            ControlRow::Resolution => {
                let presets: [(u32, u32); 5] = [
                    (1280, 720),
                    (1920, 1080),
                    (2560, 1440),
                    (3440, 1440),
                    (3840, 2160),
                ];
                let cur_idx = presets
                    .iter()
                    .position(|&(w, h)| w == self.max_width && h == self.max_height)
                    .unwrap_or(1);
                let next_idx =
                    (cur_idx as isize + dir as isize).rem_euclid(presets.len() as isize) as usize;
                let (max_width, max_height) = presets[next_idx];
                Some(UiCommand::SetResolution {
                    max_width,
                    max_height,
                })
            }
            ControlRow::Fps => {
                let presets = [24u32, 30, 60, 90, 120, 144, 165, 240];
                let cur_idx = presets.iter().position(|&f| f == self.fps).unwrap_or(2);
                let next_idx =
                    (cur_idx as isize + dir as isize).rem_euclid(presets.len() as isize) as usize;
                Some(UiCommand::SetFps(presets[next_idx]))
            }
            ControlRow::AudioSource => Some(UiCommand::ToggleAudioMute),
            ControlRow::AudioBitrate => {
                let step = if coarse { 32_000 } else { 16_000 };
                let next = (self.audio_bitrate_bps as i64 + dir as i64 * step).clamp(
                    (OPUS_MIN_KBPS * 1_000) as i64,
                    (OPUS_MAX_KBPS * 1_000) as i64,
                ) as u32;
                Some(UiCommand::SetAudioBitrateBps(next))
            }
        }
    }

    fn activate_current_row(&mut self) -> Option<UiCommand> {
        match self.current_row() {
            ControlRow::BitrateMode => self.adjust_current_row(1, false),
            ControlRow::BitrateTarget => {
                self.modal = Modal::NumericInput {
                    target: InputTarget::FixedBitrate,
                    title: "Set Fixed Video Bitrate",
                    hint: "e.g. 12000 (kbps), 12M, or 12.5m".into(),
                    buf: self.fixed_bitrate_kbps.to_string(),
                    error: None,
                };
                None
            }
            ControlRow::AbrMin => {
                self.modal = Modal::NumericInput {
                    target: InputTarget::AbrMin,
                    title: "Set ABR Min Bitrate",
                    hint: "e.g. 1500 (kbps) or 2M".into(),
                    buf: self.abr_min_kbps.to_string(),
                    error: None,
                };
                None
            }
            ControlRow::AbrMax => {
                self.modal = Modal::NumericInput {
                    target: InputTarget::AbrMax,
                    title: "Set ABR Max Bitrate",
                    hint: "e.g. 14000 (kbps) or 20M".into(),
                    buf: self.abr_max_kbps.to_string(),
                    error: None,
                };
                None
            }
            ControlRow::Qp => {
                if !self.effective_rate_control().uses_qp() {
                    self.set_toast("QP only applies in CQP or QVBR mode", ToastKind::Info);
                    return None;
                }
                let spec = self.active_encoder_info().and_then(|e| e.qp_spec.clone())?;
                self.modal = Modal::NumericInput {
                    target: InputTarget::Qp,
                    title: "Set QP / Quality",
                    hint: format!("Range {}..={}", spec.min, spec.max),
                    buf: self.qp.unwrap_or(spec.default_value).to_string(),
                    error: None,
                };
                None
            }
            ControlRow::Resolution => {
                self.modal = Modal::NumericInput {
                    target: InputTarget::Resolution,
                    title: "Set Max Resolution Cap",
                    hint: "e.g. 1920x1080 or 2560x1440".into(),
                    buf: format!("{}x{}", self.max_width, self.max_height),
                    error: None,
                };
                None
            }
            ControlRow::Fps => {
                self.modal = Modal::NumericInput {
                    target: InputTarget::Fps,
                    title: "Set Max FPS",
                    hint: format!("Range {MIN_FPS}..={MAX_FPS}"),
                    buf: self.fps.to_string(),
                    error: None,
                };
                None
            }
            ControlRow::AudioBitrate => {
                self.modal = Modal::NumericInput {
                    target: InputTarget::AudioBitrate,
                    title: "Set Opus Audio Bitrate (kbps)",
                    hint: format!("Range {OPUS_MIN_KBPS}..={OPUS_MAX_KBPS} kbps"),
                    buf: (self.audio_bitrate_bps / 1_000).to_string(),
                    error: None,
                };
                None
            }
            ControlRow::AudioSource => {
                self.open_audio_picker_loading(false);
                Some(UiCommand::RefreshAudioNodes)
            }
            ControlRow::Codec
            | ControlRow::Encoder
            | ControlRow::RateControl
            | ControlRow::SpeedPreset => self.adjust_current_row(1, false),
        }
    }

    fn parse_and_commit_input(
        &self,
        target: InputTarget,
        raw: &str,
    ) -> Result<Option<UiCommand>, String> {
        match target {
            InputTarget::FixedBitrate => {
                let kbps = parse_bitrate_kbps(raw)?;
                Ok(Some(UiCommand::SetFixedBitrate(kbps)))
            }
            InputTarget::AbrMin => {
                let kbps = parse_bitrate_kbps(raw)?;
                if kbps > self.abr_max_kbps {
                    return Err(format!("Must be <= max ({} kbps)", self.abr_max_kbps));
                }
                Ok(Some(UiCommand::SetAbrBounds {
                    min_kbps: kbps,
                    max_kbps: self.abr_max_kbps,
                }))
            }
            InputTarget::AbrMax => {
                let kbps = parse_bitrate_kbps(raw)?;
                if kbps < self.abr_min_kbps {
                    return Err(format!("Must be >= min ({} kbps)", self.abr_min_kbps));
                }
                Ok(Some(UiCommand::SetAbrBounds {
                    min_kbps: self.abr_min_kbps,
                    max_kbps: kbps,
                }))
            }
            InputTarget::Resolution => {
                let (max_width, max_height) = parse_resolution(raw)?;
                Ok(Some(UiCommand::SetResolution {
                    max_width,
                    max_height,
                }))
            }
            InputTarget::Fps => {
                let fps: u32 = raw
                    .parse()
                    .map_err(|_| "Enter a valid integer FPS".to_string())?;
                if !(MIN_FPS..=MAX_FPS).contains(&fps) {
                    return Err(format!("FPS must be in {MIN_FPS}..={MAX_FPS}"));
                }
                Ok(Some(UiCommand::SetFps(fps)))
            }
            InputTarget::Qp => {
                let qp: u32 = raw
                    .parse()
                    .map_err(|_| "Enter a valid integer QP".to_string())?;
                let (min, max) = self
                    .active_encoder_info()
                    .and_then(|e| e.qp_spec.as_ref().map(|s| (s.min, s.max)))
                    .unwrap_or((0, 255));
                if !(min..=max).contains(&qp) {
                    return Err(format!("QP must be in {min}..={max}"));
                }
                Ok(Some(UiCommand::SetQp(qp)))
            }
            InputTarget::AudioBitrate => {
                let kbps = parse_audio_bitrate_kbps(raw)?;
                Ok(Some(UiCommand::SetAudioBitrateBps(kbps * 1_000)))
            }
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<UiCommand> {
        if self.phase != AppPhase::Dashboard || !matches!(self.modal, Modal::None) {
            return None;
        }
        let pos = Position::new(mouse.column, mouse.row);

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if self.hitboxes.copy_ticket_rect.contains(pos) {
                    return Some(UiCommand::CopyTicket);
                }
                if self.hitboxes.controls_pane.contains(pos) {
                    self.focus = FocusPane::Controls;
                    for &(codec, rect) in &self.hitboxes.codec_pills.clone() {
                        if rect.contains(pos) {
                            self.selected_row = 0;
                            return self.try_select_codec(codec);
                        }
                    }
                    for &(rc, rect) in &self.hitboxes.rc_pills.clone() {
                        if rect.contains(pos) {
                            if let Some(idx) = self
                                .visible_rows()
                                .iter()
                                .position(|&r| r == ControlRow::RateControl)
                            {
                                self.selected_row = idx;
                            }
                            if self
                                .active_encoder_info()
                                .is_some_and(|e| e.supports_rate_control(rc))
                            {
                                return Some(UiCommand::SelectRateControl(rc));
                            } else {
                                self.set_toast(
                                    format!("{} unsupported by active encoder", rc.display_name()),
                                    ToastKind::Warn,
                                );
                                return None;
                            }
                        }
                    }
                    let visible = self.visible_rows();
                    for &(ctrl, rect) in &self.hitboxes.control_rows {
                        if rect.contains(pos)
                            && let Some(idx) = visible.iter().position(|&r| r == ctrl)
                        {
                            self.selected_row = idx;
                            break;
                        }
                    }
                } else if self.hitboxes.viewers_pane.contains(pos) {
                    self.focus = FocusPane::Viewers;
                } else if self.hitboxes.logs_pane.contains(pos) {
                    self.focus = FocusPane::Logs;
                }
                None
            }
            MouseEventKind::ScrollUp => {
                if self.hitboxes.logs_pane.contains(pos) {
                    self.logs_scroll_from_bottom = self
                        .logs_scroll_from_bottom
                        .saturating_add(2)
                        .min(self.last_max_logs_scroll);
                } else if self.hitboxes.controls_pane.contains(pos) {
                    self.focus = FocusPane::Controls;
                    let len = self.visible_rows().len();
                    self.selected_row = if self.selected_row == 0 {
                        len - 1
                    } else {
                        self.selected_row - 1
                    };
                } else if self.hitboxes.viewers_pane.contains(pos) {
                    self.viewers_scroll = self.viewers_scroll.saturating_sub(1);
                }
                None
            }
            MouseEventKind::ScrollDown => {
                if self.hitboxes.logs_pane.contains(pos) {
                    self.logs_scroll_from_bottom = self.logs_scroll_from_bottom.saturating_sub(2);
                } else if self.hitboxes.controls_pane.contains(pos) {
                    self.focus = FocusPane::Controls;
                    let len = self.visible_rows().len();
                    self.selected_row = (self.selected_row + 1) % len;
                } else if self.hitboxes.viewers_pane.contains(pos)
                    && self.viewers_scroll + 1 < self.viewers.len()
                {
                    self.viewers_scroll += 1;
                }
                None
            }
            _ => None,
        }
    }
}

pub fn parse_audio_bitrate_kbps(raw: &str) -> Result<u32, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(format!(
            "Enter audio bitrate in kbps ({OPUS_MIN_KBPS}..={OPUS_MAX_KBPS})"
        ));
    }
    let num = s
        .strip_suffix("kbps")
        .or_else(|| s.strip_suffix('k'))
        .unwrap_or(&s)
        .trim();
    let kbps: u32 = num
        .parse()
        .map_err(|_| format!("Enter audio bitrate in kbps ({OPUS_MIN_KBPS}..={OPUS_MAX_KBPS})"))?;
    if !(OPUS_MIN_KBPS..=OPUS_MAX_KBPS).contains(&kbps) {
        return Err(format!(
            "Audio bitrate must be in {OPUS_MIN_KBPS}..={OPUS_MAX_KBPS} kbps"
        ));
    }
    Ok(kbps)
}

pub fn parse_bitrate_kbps(raw: &str) -> Result<u32, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("Bitrate cannot be empty".into());
    }
    let kbps = if let Some(num) = s.strip_suffix("mbps").or_else(|| s.strip_suffix('m')) {
        let val: f64 = num
            .trim()
            .parse()
            .map_err(|_| "Invalid Mbps value (e.g. 12M or 12.5m)".to_string())?;
        if !val.is_finite() || val <= 0.0 {
            return Err("Bitrate must be positive".into());
        }
        (val * 1_000.0).round() as u32
    } else if let Some(num) = s.strip_suffix("kbps").or_else(|| s.strip_suffix('k')) {
        num.trim()
            .parse::<u32>()
            .map_err(|_| "Invalid kbps value".to_string())?
    } else {
        s.parse::<u32>()
            .map_err(|_| "Enter kbps (e.g. 12000) or Mbps (e.g. 12M)".to_string())?
    };

    if !(MIN_VIDEO_BITRATE_KBPS..=MAX_VIDEO_BITRATE_KBPS).contains(&kbps) {
        return Err(format!(
            "Must be in {MIN_VIDEO_BITRATE_KBPS}..={MAX_VIDEO_BITRATE_KBPS} kbps"
        ));
    }
    Ok(kbps)
}

pub fn parse_resolution(raw: &str) -> Result<(u32, u32), String> {
    let lower = raw.trim().to_ascii_lowercase();
    let Some((ws, hs)) = lower.split_once('x') else {
        return Err("Use WIDTHxHEIGHT (e.g. 1920x1080)".into());
    };
    let w: u32 = ws.trim().parse().map_err(|_| "Invalid width".to_string())?;
    let h: u32 = hs
        .trim()
        .parse()
        .map_err(|_| "Invalid height".to_string())?;
    if w < MIN_DIM || h < MIN_DIM || w > MAX_AV1_WIDTH || h > MAX_AV1_HEIGHT {
        return Err(format!(
            "Must be {MIN_DIM}x{MIN_DIM}..={MAX_AV1_WIDTH}x{MAX_AV1_HEIGHT}"
        ));
    }
    Ok((w, h))
}
