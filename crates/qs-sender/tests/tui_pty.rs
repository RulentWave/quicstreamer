#![cfg(target_os = "linux")]
// POSIX PTY integration testing requires libc openpty/ioctl/setsid calls.
#![allow(
    unsafe_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use qs_proto::{AudioCodec, VideoCodec};
use qs_receiver::{
    ClientEvent, SessionOptions,
    iroh_client::{MediaChannels, run_receiver_session},
};
use qs_sender::encoder::EncoderRegistry;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn open_pty_cloexec(ws: &libc::winsize) -> std::io::Result<(OwnedFd, OwnedFd)> {
    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    if unsafe { libc::grantpt(master.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut name_buf = [0 as libc::c_char; 128];
    let rc = unsafe { libc::ptsname_r(master.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc));
    }
    let slave_fd = unsafe {
        libc::open(
            name_buf.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, ws) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((master, slave))
}

/// Witness proving GStreamer discovered at least one supported video encoder
/// so PTY tests cannot spawn `quicstreamer-host` on encoderless CI runners.
struct AvailableEncoder(VideoCodec);

impl AvailableEncoder {
    fn discover() -> Option<Self> {
        let registry = EncoderRegistry::discover().unwrap();
        registry.supported_codecs().into_iter().next().map(Self)
    }

    const fn codec(&self) -> VideoCodec {
        self.0
    }
}

struct PtySession {
    master: OwnedFd,
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
    ticket_file: PathBuf,
    config_dir: PathBuf,
}

impl PtySession {
    fn spawn(
        encoder: &AvailableEncoder,
        args: &[&str],
        ticket_file: PathBuf,
        cols: u16,
        rows: u16,
    ) -> Self {
        Self::spawn_with_removed_env(encoder, args, ticket_file, cols, rows, &[])
    }

    fn spawn_with_removed_env(
        _encoder: &AvailableEncoder,
        args: &[&str],
        ticket_file: PathBuf,
        cols: u16,
        rows: u16,
        removed_env: &[&str],
    ) -> Self {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (master, slave) = open_pty_cloexec(&ws).expect("openpty failed");
        let slave_in = slave.try_clone().unwrap();
        let slave_out = slave.try_clone().unwrap();
        let slave_err = slave;
        let slave_raw = slave_out.as_raw_fd();

        let config_dir = std::env::temp_dir().join(format!(
            "qs-pty-cfg-{}-{}",
            std::process::id(),
            ticket_file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("default")
        ));
        let _ = fs::remove_dir_all(&config_dir);
        fs::create_dir_all(&config_dir).unwrap();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quicstreamer-host"));
        cmd.args(args)
            .env("XDG_CONFIG_HOME", &config_dir)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));
        for key in removed_env {
            cmd.env_remove(key);
        }

        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd.spawn().expect("failed to spawn quicstreamer-host");
        let output = Arc::new(Mutex::new(Vec::new()));
        let out_clone = Arc::clone(&output);
        let reader_fd = master.try_clone().unwrap();
        let reader = thread::spawn(move || {
            let mut file = fs::File::from(reader_fd);
            let mut buf = [0u8; 4096];
            loop {
                match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = out_clone.lock() {
                            guard.extend_from_slice(&buf[..n]);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        Self {
            master,
            child,
            output,
            reader: Some(reader),
            ticket_file,
            config_dir,
        }
    }

    async fn send_bytes(&self, bytes: &[u8]) {
        let fd = self.master.try_clone().unwrap();
        let payload = bytes.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut f = fs::File::from(fd);
            f.write_all(&payload).unwrap();
            f.flush().unwrap();
        })
        .await
        .unwrap();
    }

    fn read_valid_ticket(&self) -> Option<String> {
        let text = fs::read_to_string(&self.ticket_file).ok()?;
        let t = text.trim();
        t.starts_with("qst1_").then(|| t.to_string())
    }

    fn output_tail(&self, max_chars: usize) -> String {
        self.captured_text()
            .chars()
            .rev()
            .take(max_chars)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>()
    }

    async fn wait_for_ticket(&mut self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(ticket) = self.read_valid_ticket() {
                return ticket;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                if let Some(ticket) = self.read_valid_ticket() {
                    return ticket;
                }
                if let Some(r) = self.reader.take() {
                    let _ = r.join();
                }
                panic!(
                    "host exited early ({status}) before writing ticket file {}; tail={}",
                    self.ticket_file.display(),
                    self.output_tail(500)
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "timed out waiting for ticket file {}; tail={}",
            self.ticket_file.display(),
            self.output_tail(500)
        );
    }

    fn captured_text(&self) -> String {
        let bytes = self.output.lock().unwrap().clone();
        String::from_utf8_lossy(&bytes).to_string()
    }

    fn wait_exit(mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                if let Some(r) = self.reader.take() {
                    let _ = r.join();
                }
                let _ = fs::remove_file(&self.ticket_file);
                let _ = fs::remove_dir_all(&self.config_dir);
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let status = self.child.wait().unwrap();
                panic!(
                    "host did not exit cleanly within {timeout:?} (killed status={status:?}); tail={}",
                    self.output_tail(500)
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = fs::remove_file(&self.ticket_file);
        let _ = fs::remove_dir_all(&self.config_dir);
    }
}

async fn expect_event<F>(
    rx: &mut mpsc::Receiver<ClientEvent>,
    timeout: Duration,
    mut pred: F,
    label: &str,
) where
    F: FnMut(&ClientEvent) -> bool,
{
    tokio::time::timeout(timeout, async {
        while let Some(ev) = rx.recv().await {
            if pred(&ev) {
                return;
            }
        }
        panic!("event channel closed before {label}");
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

#[tokio::test]
async fn pty_setup_standby_start_live_mute_stop_reconfigure_restart_same_ticket() {
    let Some(encoder) = AvailableEncoder::discover() else {
        return;
    };
    let ticket_file =
        std::env::temp_dir().join(format!("qs-pty-ticket-{}.txt", std::process::id()));
    let _ = fs::remove_file(&ticket_file);
    let ticket_arg = ticket_file.to_string_lossy().to_string();
    let codec_arg = encoder.codec().config_key();

    let mut pty = PtySession::spawn(
        &encoder,
        &[
            "--synthetic",
            "--no-relays",
            "--codec",
            codec_arg,
            "--width",
            "640",
            "--height",
            "360",
            "--fps",
            "30",
            "--ticket-file",
            &ticket_arg,
        ],
        ticket_file,
        120,
        36,
    );

    let ticket = pty.wait_for_ticket(Duration::from_secs(10)).await;
    assert!(ticket.starts_with("qst1_"));

    let cancel = CancellationToken::new();
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (ev_tx, mut ev_rx) = mpsc::channel(64);
    let (v_tx, mut v_rx) = mpsc::channel(64);
    let (a_tx, _a_rx) = mpsc::channel(64);
    let decoded_fps = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0));
    let opts = SessionOptions {
        ticket: ticket.clone(),
        viewer_name: Some("PtyViewer".into()),
        supported_video: VideoCodec::ALL.to_vec(),
        supported_audio: vec![AudioCodec::Opus],
        use_relays: false,
    };
    let task_cancel = cancel.clone();
    tokio::spawn(async move {
        run_receiver_session(
            opts,
            cmd_rx,
            ev_tx,
            MediaChannels {
                video_tx: v_tx,
                audio_tx: a_tx,
            },
            decoded_fps,
            task_cancel,
        )
        .await;
    });

    // 1. Viewer connects in Standby while host is in Setup.
    expect_event(
        &mut ev_rx,
        Duration::from_secs(10),
        |ev| matches!(ev, ClientEvent::StreamStandby),
        "initial Standby",
    )
    .await;

    // 2. Press 's' in TUI to start streaming.
    pty.send_bytes(b"s").await;
    let first_video = tokio::time::timeout(Duration::from_secs(12), v_rx.recv())
        .await
        .expect("timed out waiting for first video frame after starting")
        .expect("video channel closed");
    assert!(!first_video.0.is_empty());

    // 3. Soft mute toggle with 'm'.
    pty.send_bytes(b"m").await;
    expect_event(
        &mut ev_rx,
        Duration::from_secs(5),
        |ev| matches!(ev, ClientEvent::AudioMuteChanged(true)),
        "AudioMuteChanged(true)",
    )
    .await;

    // 4. Stop stream back to Standby with 'x' (same persistent ticket).
    pty.send_bytes(b"x").await;
    expect_event(
        &mut ev_rx,
        Duration::from_secs(8),
        |ev| matches!(ev, ClientEvent::StreamStandby),
        "return to Standby",
    )
    .await;
    // Drain any buffered session-1 video frames so step 6 proves session 2 produces fresh video.
    while v_rx.try_recv().is_ok() {}

    // 5. Reconfigure bitrate (Down x5 -> Bitrate row, Right -> step 8000 -> 12000 kbps).
    pty.send_bytes(b"\x1b[B\x1b[B\x1b[B\x1b[B\x1b[B\x1b[C")
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 6. Restart streaming on the same ticket with 's' again and assert reconfigured bitrate.
    pty.send_bytes(b"s").await;
    let second_video = tokio::time::timeout(Duration::from_secs(12), v_rx.recv())
        .await
        .expect("timed out waiting for video frame after restart")
        .expect("video channel closed");
    assert!(!second_video.0.is_empty());
    expect_event(
        &mut ev_rx,
        Duration::from_secs(8),
        |ev| {
            matches!(
                ev,
                ClientEvent::Stats {
                    host_bitrate_kbps: 12_000,
                    ..
                }
            )
        },
        "reconfigured host_bitrate_kbps == 12_000",
    )
    .await;

    // 7. Clean quit with 'q' and assert terminal teardown sequences in safe order.
    let output_ref = std::sync::Arc::clone(&pty.output);
    pty.send_bytes(b"q").await;
    let status = pty.wait_exit(Duration::from_secs(8));
    assert!(status.success(), "expected clean exit, got {status}");
    let raw_out = String::from_utf8_lossy(&output_ref.lock().unwrap()).to_string();
    let disable_mouse = raw_out
        .rfind("\x1b[?1000l")
        .expect("missing disable mouse capture");
    let show_cursor = raw_out.rfind("\x1b[?25h").expect("missing show cursor");
    let leave_alt = raw_out
        .rfind("\x1b[?1049l")
        .expect("missing leave alternate screen");
    let last_live_draw = raw_out
        .rfind("12.00 Mbps")
        .expect("missing reconfigured 12.00 Mbps Live draw");
    assert!(
        disable_mouse > last_live_draw
            && show_cursor > last_live_draw
            && leave_alt > last_live_draw,
        "terminal teardown escapes must appear after the last Live draw"
    );
    assert!(
        disable_mouse < show_cursor && show_cursor < leave_alt,
        "teardown escapes must execute in safe order: disable_mouse < show_cursor < leave_alt"
    );
    drop(cmd_tx);
    cancel.cancel();
}

#[tokio::test]
async fn pty_tui_appends_debug_logs_to_file_without_ansi() {
    let Some(encoder) = AvailableEncoder::discover() else {
        return;
    };
    const PRIOR_LINE: &str = "prior session line\n";
    let ticket_file =
        std::env::temp_dir().join(format!("qs-pty-log-ticket-{}.txt", std::process::id()));
    let log_file = std::env::temp_dir().join(format!("qs-pty-debug-{}.log", std::process::id()));
    let _ = fs::remove_file(&ticket_file);
    let _ = fs::remove_file(&log_file);
    fs::write(&log_file, PRIOR_LINE).unwrap();

    let ticket_arg = ticket_file.to_string_lossy().to_string();
    let log_arg = log_file.to_string_lossy().to_string();

    let mut pty = PtySession::spawn_with_removed_env(
        &encoder,
        &[
            "--synthetic",
            "--no-relays",
            "--ticket-file",
            &ticket_arg,
            "--log-file",
            &log_arg,
        ],
        ticket_file,
        120,
        36,
        &["RUST_LOG"],
    );

    let ticket = pty.wait_for_ticket(Duration::from_secs(10)).await;
    assert!(ticket.starts_with("qst1_"));

    pty.send_bytes(b"q").await;
    let status = pty.wait_exit(Duration::from_secs(8));
    assert!(status.success(), "expected clean exit, got {status}");

    let contents = fs::read_to_string(&log_file).unwrap();
    let _ = fs::remove_file(&log_file);

    assert!(
        contents.starts_with(PRIOR_LINE),
        "log file must preserve prior content: {contents:?}"
    );
    assert!(
        contents.contains("INFO"),
        "log file missing INFO entries: {contents:?}"
    );
    assert!(
        contents.contains("DEBUG"),
        "log file missing DEBUG entries: {contents:?}"
    );
    assert!(
        contents.contains("Appending logs to"),
        "log file missing startup append message: {contents:?}"
    );
    assert!(
        !contents.contains("\x1b["),
        "log file must not contain ANSI escape sequences: {contents:?}"
    );
}
