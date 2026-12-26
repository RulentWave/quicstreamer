#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

const PRIOR_LINE: &str = "prior log line\n";
const INVALID_FILTER: &str = "=invalid[";
const MSG_TRACE: &str = "marker_trace_event";
const MSG_DEBUG: &str = "marker_debug_event";
const MSG_INFO: &str = "marker_info_event";
const MSG_WARN: &str = "marker_warn_event";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "qs-sender-logging-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Default)]
struct SharedBuf {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl SharedBuf {
    fn contents(&self) -> String {
        let guard = self.bytes.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }
}

struct SharedBufGuard {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl Write for SharedBufGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.bytes.lock().unwrap();
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedBuf {
    type Writer = SharedBufGuard;

    fn make_writer(&'a self) -> Self::Writer {
        SharedBufGuard {
            bytes: Arc::clone(&self.bytes),
        }
    }
}

fn emit_sample_events() {
    tracing::trace!("{MSG_TRACE}");
    tracing::debug!("{MSG_DEBUG}");
    tracing::info!("{MSG_INFO}");
    tracing::warn!("{MSG_WARN}");
}

#[test]
fn invalid_filter_fixture_is_rejected_by_env_filter() {
    assert!(EnvFilter::try_new(INVALID_FILTER).is_err());
}

#[test]
fn open_rejects_empty_and_directory_paths() {
    let dir = TempDir::new("invalid-paths");
    assert!(LogFileWriter::open(Path::new("")).is_err());
    assert!(LogFileWriter::open(&dir.path).is_err());
}

#[test]
fn open_creates_nested_dirs_appends_sets_0600_and_survives_poison() {
    let dir = TempDir::new("open-append");
    let log_path = dir.path.join("nested").join("dir").join("host.log");

    let first = LogFileWriter::open(&log_path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "newly created log file must be mode 0o600");
    }
    first
        .make_writer()
        .write_all(PRIOR_LINE.as_bytes())
        .unwrap();
    drop(first);

    let second = LogFileWriter::open(&log_path).unwrap();
    second.poison_for_test();
    second.make_writer().write_all(b"after poison\n").unwrap();
    second.make_writer().flush().unwrap();
    drop(second);

    let contents = fs::read_to_string(&log_path).unwrap();
    assert_eq!(contents, format!("{PRIOR_LINE}after poison\n"));
}

#[test]
fn headless_subscriber_splits_console_and_file_filters_without_ansi() {
    assert!(EnvFilter::try_new(INVALID_FILTER).is_err());

    let cases = [
        (
            None,
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            None,
            false,
            (false, false, true, true),
            (false, false, false, false),
        ),
        (
            Some("trace"),
            true,
            (true, true, true, true),
            (true, true, true, true),
        ),
        (
            Some("warn"),
            true,
            (false, false, false, true),
            (false, false, false, true),
        ),
        (
            Some(""),
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            Some("   "),
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            Some(INVALID_FILTER),
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            Some("debug"),
            false,
            (false, true, true, true),
            (false, false, false, false),
        ),
    ];

    let dir = TempDir::new("headless-matrix");
    for (idx, (rust_log, with_file, exp_console, exp_file)) in cases.into_iter().enumerate() {
        let console = SharedBuf::default();
        let file_path = dir.path.join(format!("case-{idx}.log"));
        let writer = with_file.then(|| LogFileWriter::open(&file_path).unwrap());
        let sub = build_headless_subscriber_with_writer(console.clone(), rust_log, writer);

        tracing::subscriber::with_default(sub, emit_sample_events);

        let console_out = console.contents();
        assert_eq!(
            console_out.contains(MSG_TRACE),
            exp_console.0,
            "case {idx} console trace"
        );
        assert_eq!(
            console_out.contains(MSG_DEBUG),
            exp_console.1,
            "case {idx} console debug"
        );
        assert_eq!(
            console_out.contains(MSG_INFO),
            exp_console.2,
            "case {idx} console info"
        );
        assert_eq!(
            console_out.contains(MSG_WARN),
            exp_console.3,
            "case {idx} console warn"
        );

        if with_file {
            let file_out = fs::read_to_string(&file_path).unwrap();
            assert!(
                !file_out.contains("\x1b["),
                "case {idx} file must not contain ANSI"
            );
            assert_eq!(
                file_out.contains(MSG_TRACE),
                exp_file.0,
                "case {idx} file trace"
            );
            assert_eq!(
                file_out.contains(MSG_DEBUG),
                exp_file.1,
                "case {idx} file debug"
            );
            assert_eq!(
                file_out.contains(MSG_INFO),
                exp_file.2,
                "case {idx} file info"
            );
            assert_eq!(
                file_out.contains(MSG_WARN),
                exp_file.3,
                "case {idx} file warn"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn tui_subscriber_splits_buffer_and_file_filters_without_ansi() {
    assert!(EnvFilter::try_new(INVALID_FILTER).is_err());

    let cases = [
        (
            None,
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            None,
            false,
            (false, false, true, true),
            (false, false, false, false),
        ),
        (
            Some("trace"),
            true,
            (true, true, true, true),
            (true, true, true, true),
        ),
        (
            Some("warn"),
            true,
            (false, false, false, true),
            (false, false, false, true),
        ),
        (
            Some(""),
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            Some("   "),
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            Some(INVALID_FILTER),
            true,
            (false, false, true, true),
            (false, true, true, true),
        ),
        (
            Some("debug"),
            false,
            (false, true, true, true),
            (false, false, false, false),
        ),
    ];

    let dir = TempDir::new("tui-matrix");
    for (idx, (rust_log, with_file, exp_tui, exp_file)) in cases.into_iter().enumerate() {
        let log_buffer = crate::tui::LogBuffer::new();
        let file_path = dir.path.join(format!("tui-case-{idx}.log"));
        let writer = with_file.then(|| LogFileWriter::open(&file_path).unwrap());
        let sub = build_tui_subscriber(&log_buffer, rust_log, writer);

        tracing::subscriber::with_default(sub, emit_sample_events);

        let tui_out = log_buffer
            .snapshot()
            .into_iter()
            .map(|entry| entry.message.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            tui_out.contains(MSG_TRACE),
            exp_tui.0,
            "case {idx} tui trace"
        );
        assert_eq!(
            tui_out.contains(MSG_DEBUG),
            exp_tui.1,
            "case {idx} tui debug"
        );
        assert_eq!(tui_out.contains(MSG_INFO), exp_tui.2, "case {idx} tui info");
        assert_eq!(tui_out.contains(MSG_WARN), exp_tui.3, "case {idx} tui warn");

        if with_file {
            let file_out = fs::read_to_string(&file_path).unwrap();
            assert!(
                !file_out.contains("\x1b["),
                "case {idx} file must not contain ANSI"
            );
            assert_eq!(
                file_out.contains(MSG_TRACE),
                exp_file.0,
                "case {idx} file trace"
            );
            assert_eq!(
                file_out.contains(MSG_DEBUG),
                exp_file.1,
                "case {idx} file debug"
            );
            assert_eq!(
                file_out.contains(MSG_INFO),
                exp_file.2,
                "case {idx} file info"
            );
            assert_eq!(
                file_out.contains(MSG_WARN),
                exp_file.3,
                "case {idx} file warn"
            );
        }
    }
}
