pub mod log_layer;
pub mod state;
pub mod terminal;
pub mod ui;

pub use log_layer::{LogBuffer, LogEntry, sanitize_terminal_text};
pub use state::{
    AppPhase, AudioPickerSelection, ControlRow, FocusPane, InputTarget, Modal, OPUS_MAX_KBPS,
    OPUS_MIN_KBPS, ToastKind, TuiApp, UiCommand, parse_audio_bitrate_kbps, parse_bitrate_kbps,
    parse_fps, parse_qp, parse_resolution,
};
pub use terminal::TerminalGuard;
pub use ui::render;

#[cfg(test)]
mod tests;
