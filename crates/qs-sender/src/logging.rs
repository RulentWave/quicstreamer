use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, anyhow};
use tracing::Subscriber;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

pub const DEFAULT_CONSOLE_FILTER: &str = "info";
pub const DEFAULT_FILE_FILTER: &str = "debug";

/// Shared, append-only log file writer that writes directly to the OS file
/// descriptor without an intermediate `BufWriter` so log lines appear promptly
/// and survive crashes.
#[derive(Clone, Debug)]
pub struct LogFileWriter {
    file: Arc<Mutex<File>>,
}

impl LogFileWriter {
    /// Open or create a log file in append mode, creating missing parent
    /// directories first and setting `0o600` permissions on newly created files
    /// on Unix.
    pub fn open(path: &Path) -> Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(anyhow!("log file path cannot be empty"));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create log directory {}", parent.display()))?;
        }

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let file = opts
            .open(path)
            .with_context(|| format!("failed to open log file {}", path.display()))?;
        Ok(Self {
            file: Arc::new(Mutex::new(file)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, File> {
        self.file.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn poison_for_test(&self) {
        let inner = Arc::clone(&self.file);
        let _ = std::thread::spawn(move || {
            let _guard = inner.lock().unwrap();
            panic!("intentional poison for test");
        })
        .join();
    }
}

pub struct LogFileGuard<'a> {
    guard: MutexGuard<'a, File>,
}

impl Write for LogFileGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.guard.flush()
    }
}

impl<'a> MakeWriter<'a> for LogFileWriter {
    type Writer = LogFileGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LogFileGuard { guard: self.lock() }
    }
}

/// Parse a `RUST_LOG`-style directive string, falling back to
/// `default_directive` when unset, blank, or unparseable.
pub fn resolve_env_filter(rust_log: Option<&str>, default_directive: &'static str) -> EnvFilter {
    if let Some(raw) = rust_log {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && let Ok(filter) = EnvFilter::try_new(trimmed)
        {
            return filter;
        }
    }
    EnvFilter::new(default_directive)
}

#[cfg(target_os = "linux")]
pub enum HostConsoleTarget {
    Tui(crate::tui::LogBuffer),
    Headless,
}

/// Build a subscriber with separate per-layer filters for headless console
/// output and an optional plain-text append-only log file.
pub fn build_headless_subscriber_with_writer<W>(
    console_writer: W,
    rust_log: Option<&str>,
    log_file: Option<LogFileWriter>,
) -> impl Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let console_filter = resolve_env_filter(rust_log, DEFAULT_CONSOLE_FILTER);
    let file_filter = resolve_env_filter(rust_log, DEFAULT_FILE_FILTER);

    let console_layer = fmt::layer()
        .with_writer(console_writer)
        .with_filter(console_filter);
    let file_layer = log_file.map(|writer| {
        fmt::layer()
            .with_ansi(false)
            .with_target(true)
            .with_writer(writer)
            .with_filter(file_filter)
    });

    tracing_subscriber::registry()
        .with(console_layer)
        .with(file_layer)
}

/// Build a subscriber with separate per-layer filters for the TUI `LogBuffer`
/// and an optional plain-text append-only log file.
#[cfg(target_os = "linux")]
pub fn build_tui_subscriber(
    log_buffer: &crate::tui::LogBuffer,
    rust_log: Option<&str>,
    log_file: Option<LogFileWriter>,
) -> impl Subscriber + Send + Sync {
    let console_filter = resolve_env_filter(rust_log, DEFAULT_CONSOLE_FILTER);
    let file_filter = resolve_env_filter(rust_log, DEFAULT_FILE_FILTER);

    let tui_layer = log_buffer.layer().with_filter(console_filter);
    let file_layer = log_file.map(|writer| {
        fmt::layer()
            .with_ansi(false)
            .with_target(true)
            .with_writer(writer)
            .with_filter(file_filter)
    });

    tracing_subscriber::registry()
        .with(tui_layer)
        .with(file_layer)
}

/// Initialize global tracing for `quicstreamer-host`, opening `log_file_path`
/// before installing the subscriber so invalid paths fail fast.
#[cfg(target_os = "linux")]
pub fn init_host_logging(
    console_target: HostConsoleTarget,
    log_file_path: Option<&Path>,
) -> Result<()> {
    let log_file = log_file_path.map(LogFileWriter::open).transpose()?;
    let rust_log = std::env::var("RUST_LOG").ok();

    match console_target {
        HostConsoleTarget::Tui(log_buffer) => {
            let _ = build_tui_subscriber(&log_buffer, rust_log.as_deref(), log_file).try_init();
        }
        HostConsoleTarget::Headless => {
            let _ =
                build_headless_subscriber_with_writer(io::stdout, rust_log.as_deref(), log_file)
                    .try_init();
        }
    }

    if let Some(path) = log_file_path {
        tracing::info!("Appending logs to {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
