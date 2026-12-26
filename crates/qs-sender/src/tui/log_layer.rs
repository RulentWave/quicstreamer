use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

const MAX_LOG_ENTRIES: usize = 500;

pub(crate) const fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Strip ECMA-48 / ANSI escape sequences (7-bit and 8-bit C1 CSI, OSC, DCS, SOS,
/// PM, APC, nF intermediates, and two-char ESC) and replace remaining control or
/// Unicode bidi override characters with spaces so untrusted viewer names or
/// PipeWire/GStreamer strings cannot inject terminal control codes or spoof text.
pub fn sanitize_terminal_text(input: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Ground,
        Esc,
        EscIntermediate,
        Csi,
        StringWaitSt { allow_bel: bool },
        StringEsc { allow_bel: bool },
    }

    let mut out = String::with_capacity(input.len());
    let mut state = State::Ground;

    for c in input.chars() {
        if !matches!(state, State::StringWaitSt { .. } | State::StringEsc { .. }) {
            match c {
                '\x1b' => {
                    state = State::Esc;
                    continue;
                }
                '\u{009B}' => {
                    state = State::Csi;
                    continue;
                }
                '\u{009D}' => {
                    state = State::StringWaitSt { allow_bel: true };
                    continue;
                }
                '\u{0090}' | '\u{0098}' | '\u{009E}' | '\u{009F}' => {
                    state = State::StringWaitSt { allow_bel: false };
                    continue;
                }
                '\x18' | '\x1a'
                    if matches!(state, State::Esc | State::EscIntermediate | State::Csi) =>
                {
                    state = State::Ground;
                    continue;
                }
                _ => {}
            }
        }
        state = match state {
            State::Ground => {
                if c.is_control() || is_bidi_control(c) {
                    out.push(' ');
                } else {
                    out.push(c);
                }
                State::Ground
            }
            State::Esc => match c {
                '[' => State::Csi,
                ']' => State::StringWaitSt { allow_bel: true },
                'P' | 'X' | '^' | '_' => State::StringWaitSt { allow_bel: false },
                ' '..='/' => State::EscIntermediate,
                '\x00'..='\x17' | '\x19' | '\x1C'..='\x1F' | '\x7F' => State::Esc,
                _ => State::Ground,
            },
            State::EscIntermediate => match c {
                ' '..='/' => State::EscIntermediate,
                '\x00'..='\x17' | '\x19' | '\x1C'..='\x1F' | '\x7F' => State::EscIntermediate,
                _ => State::Ground,
            },
            State::Csi => {
                if ('@'..='~').contains(&c) {
                    State::Ground
                } else {
                    State::Csi
                }
            }
            State::StringWaitSt { allow_bel } => match c {
                '\x07' if allow_bel => State::Ground,
                '\u{009C}' => State::Ground,
                '\x1b' => State::StringEsc { allow_bel },
                _ => State::StringWaitSt { allow_bel },
            },
            State::StringEsc { allow_bel } => match c {
                '\\' => State::Ground,
                '\x1b' => State::StringEsc { allow_bel },
                '\x07' if allow_bel => State::Ground,
                '\u{009C}' => State::Ground,
                _ => State::StringWaitSt { allow_bel },
            },
        };
    }

    out
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub timestamp: Arc<str>,
    pub level: Level,
    pub target: Arc<str>,
    pub message: Arc<str>,
}

#[derive(Debug, Clone, Default)]
pub struct LogBuffer {
    inner: Arc<Mutex<VecDeque<LogEntry>>>,
}

impl LogBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<LogEntry>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, entry: LogEntry) {
        let mut guard = self.lock();
        if guard.len() >= MAX_LOG_ENTRIES {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        self.lock().iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    #[cfg(test)]
    pub(crate) fn poison_for_test(&self) {
        let inner = Arc::clone(&self.inner);
        let _ = std::thread::spawn(move || {
            let _g = inner.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
    }

    pub fn layer(&self) -> LogBufferLayer {
        LogBufferLayer {
            buffer: self.clone(),
        }
    }
}

pub struct LogBufferLayer {
    buffer: LogBuffer,
}

struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

impl Visit for MessageVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }
}

fn format_hms_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        % 86_400;
    let h = secs / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

impl<S: Subscriber> Layer<S> for LogBufferLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = MessageVisitor {
            message: String::new(),
            fields: Vec::new(),
        };
        event.record(&mut visitor);
        let msg = if visitor.fields.is_empty() {
            visitor.message
        } else if visitor.message.is_empty() {
            visitor.fields.join(" ")
        } else {
            format!("{} {}", visitor.message, visitor.fields.join(" "))
        };
        let meta = event.metadata();
        let target = meta
            .target()
            .rsplit("::")
            .next()
            .unwrap_or(meta.target())
            .to_string();
        self.buffer.push(LogEntry {
            timestamp: Arc::from(format_hms_utc()),
            level: *meta.level(),
            target: Arc::from(sanitize_terminal_text(&target)),
            message: Arc::from(sanitize_terminal_text(&msg)),
        });
    }
}
