#![cfg(target_os = "linux")]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use qs_proto::{
    AudioCodec, BitrateMode, KeyframeReason, MediaKind, SessionTicket, VideoCodec, VideoConfig,
};
use qs_receiver::{
    ClientEvent, ConnectionCommand, MediaPayload, SessionOptions,
    iroh_client::{self, MediaChannels},
};
use qs_sender::config::{HostConfig, RateControlMode};
use qs_sender::encoder::EncoderRegistry;
use tokio::sync::mpsc;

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

struct PtySession {
    master: OwnedFd,
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
    ticket_file: PathBuf,
    config_dir: PathBuf,
}

impl PtySession {
    fn spawn(args: &[&str], ticket_file: PathBuf, cols: u16, rows: u16) -> Self {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (master, slave) = open_pty_cloexec(&ws).expect("openpty (cloexec) failed");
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
        fs::create_dir_all(&config_dir).expect("failed to create temp XDG_CONFIG_HOME");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quicstreamer-host"));
        cmd.args(args)
            .env("XDG_CONFIG_HOME", &config_dir)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));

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

    fn send_bytes(&self, bytes: &[u8]) {
        let mut f = fs::File::from(self.master.try_clone().unwrap());
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
    }

    async fn send_bytes_async(&self, bytes: &[u8]) {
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

    fn output_len(&self) -> usize {
        self.output.lock().unwrap().len()
    }

    fn captured_text(&self) -> String {
        let guard = self.output.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }

    fn captured_text_since(&self, offset: usize) -> String {
        let guard = self.output.lock().unwrap();
        let start = offset.min(guard.len());
        String::from_utf8_lossy(&guard[start..]).into_owned()
    }

    fn wait_for_ticket(&self, timeout: Duration) -> SessionTicket {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(content) = fs::read_to_string(&self.ticket_file) {
                let trimmed = content.trim();
                if let Ok(ticket) = SessionTicket::decode(trimmed) {
                    return ticket;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for ticket file {}; captured PTY:\n{}",
                self.ticket_file.display(),
                self.captured_text()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    async fn wait_for_ticket_async(&self, timeout: Duration) -> SessionTicket {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Ok(content) = tokio::fs::read_to_string(&self.ticket_file).await {
                let trimmed = content.trim();
                if let Ok(ticket) = SessionTicket::decode(trimmed) {
                    return ticket;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for ticket file {}; captured PTY:\n{}",
                self.ticket_file.display(),
                self.captured_text()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_for_saved_config_async(&self, timeout: Duration) -> HostConfig {
        let path = self.config_dir.join("quicstreamer").join("config.toml");
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if matches!(tokio::fs::try_exists(&path).await, Ok(true)) {
                let p = path.clone();
                if let Ok(Ok(cfg)) =
                    tokio::task::spawn_blocking(move || HostConfig::load_from(&p)).await
                {
                    return cfg;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for saved config at {}; captured PTY:\n{}",
                path.display(),
                self.captured_text()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn wait_for_output(&self, needle: &str, timeout: Duration) {
        self.wait_for_output_since(0, needle, timeout);
    }

    fn wait_for_output_since(&self, offset: usize, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.captured_text_since(offset).contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} in PTY output since byte {offset}:\n{}",
                self.captured_text_since(offset)
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    async fn wait_for_output_since_async(&self, offset: usize, needle: &str, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.captured_text_since(offset).contains(needle) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {needle:?} in PTY output since byte {offset}:\n{}",
                self.captured_text_since(offset)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                if let Some(h) = self.reader.take() {
                    let _ = h.join();
                }
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                if let Some(h) = self.reader.take() {
                    let _ = h.join();
                }
                panic!(
                    "child did not exit within {timeout:?}; captured PTY:\n{}",
                    self.captured_text()
                );
            }
            thread::sleep(Duration::from_millis(40));
        }
    }

    async fn wait_exit_async(mut self, timeout: Duration) -> (std::process::ExitStatus, String) {
        tokio::task::spawn_blocking(move || {
            let status = self.wait_exit(timeout);
            let out = self.captured_text();
            (status, out)
        })
        .await
        .unwrap()
    }

    fn send_sigint(&self) {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGINT);
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Safe to join because `open_pty_cloexec` prevents sibling children from inheriting slave_fd.
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.ticket_file);
        let _ = fs::remove_dir_all(&self.config_dir);
    }
}

fn temp_ticket_path(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("qs-pty-{label}-{}.ticket", std::process::id()))
}

#[test]
fn hardware_pty_synthetic_tui_lifecycle_controls_and_clean_restore() {
    let reg = EncoderRegistry::discover().unwrap();
    if reg.supported_codecs().is_empty() {
        return;
    }
    let ticket_file = temp_ticket_path("tui");
    let _ = fs::remove_file(&ticket_file);
    let ticket_str = ticket_file.to_string_lossy().into_owned();

    let mut sess = PtySession::spawn(
        &[
            "--synthetic",
            "--no-relays",
            "--width",
            "640",
            "--height",
            "360",
            "--fps",
            "30",
            "--ticket-file",
            &ticket_str,
        ],
        ticket_file,
        120,
        36,
    );

    let _ticket = sess.wait_for_ticket(Duration::from_secs(10));
    sess.wait_for_output("\x1b[?1049h", Duration::from_secs(5));
    sess.wait_for_output("QuicStreamer Host", Duration::from_secs(5));
    sess.wait_for_output("Controls", Duration::from_secs(5));

    // Drive real interactive keystrokes through the PTY.
    sess.send_bytes(b"?");
    sess.wait_for_output("Keyboard & Mouse Help", Duration::from_secs(5));
    sess.send_bytes(b"\x1b"); // Esc closes Help
    thread::sleep(Duration::from_millis(150));
    sess.send_bytes(b"m"); // Mute audio
    thread::sleep(Duration::from_millis(150));
    sess.send_bytes(b"m"); // Unmute audio
    thread::sleep(Duration::from_millis(150));
    sess.send_bytes(b"f"); // Force keyframe
    thread::sleep(Duration::from_millis(150));
    sess.send_bytes(b"\t"); // Switch pane
    thread::sleep(Duration::from_millis(150));
    sess.send_bytes(b"q"); // Quit cleanly

    let status = sess.wait_exit(Duration::from_secs(6));
    assert!(status.success(), "expected exit 0, got {status:?}");

    let out = sess.captured_text();
    assert!(out.contains("\x1b[?1000l"), "missing DisableMouseCapture");
    assert!(out.contains("\x1b[?25h"), "missing cursor Show");
    assert!(out.contains("\x1b[?1049l"), "missing LeaveAlternateScreen");
}

#[test]
fn hardware_pty_synthetic_headless_prints_ticket_and_exits_on_sigint() {
    let reg = EncoderRegistry::discover().unwrap();
    if reg.supported_codecs().is_empty() {
        return;
    }
    let ticket_file = temp_ticket_path("headless");
    let _ = fs::remove_file(&ticket_file);
    let ticket_str = ticket_file.to_string_lossy().into_owned();

    let mut sess = PtySession::spawn(
        &[
            "--synthetic",
            "--no-tui",
            "--no-relays",
            "--width",
            "640",
            "--height",
            "360",
            "--fps",
            "30",
            "--ticket-file",
            &ticket_str,
        ],
        ticket_file,
        100,
        30,
    );

    let _ticket = sess.wait_for_ticket(Duration::from_secs(10));
    sess.wait_for_output("Session Ticket", Duration::from_secs(5));

    sess.send_sigint();
    let status = sess.wait_exit(Duration::from_secs(6));
    assert!(
        status.success(),
        "expected clean SIGINT exit 0, got {status:?}"
    );
}

async fn wait_viewer_event<F, T>(
    rx: &mut mpsc::Receiver<ClientEvent>,
    timeout: Duration,
    label: &str,
    mut f: F,
) -> T
where
    F: FnMut(ClientEvent) -> Option<T>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remain.is_zero(), "timed out waiting for {label}");
        match tokio::time::timeout(remain, rx.recv()).await {
            Ok(Some(ev)) => {
                if let Some(val) = f(ev) {
                    return val;
                }
            }
            other => panic!("unexpected event while waiting for {label}: {other:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameExpectation {
    Any,
    Keyframe,
    Delta,
}

async fn recv_fresh_video(
    rx: &mut mpsc::Receiver<MediaPayload>,
    timeout: Duration,
    expect: FrameExpectation,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remain.is_zero(),
            "timed out waiting for fresh video frame ({expect:?})"
        );
        let MediaPayload(buf) = tokio::time::timeout(remain, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for video payload ({expect:?})"))
            .expect("video_rx closed");
        let (kind, is_key, _, data) = MediaPayload::decode(&buf).unwrap();
        assert_eq!(kind, MediaKind::Video);
        assert!(!data.is_empty());
        match expect {
            FrameExpectation::Any => return,
            FrameExpectation::Keyframe if is_key => return,
            FrameExpectation::Delta if !is_key => return,
            FrameExpectation::Keyframe | FrameExpectation::Delta => continue,
        }
    }
}

async fn recv_fresh_audio(rx: &mut mpsc::Receiver<MediaPayload>, timeout: Duration) {
    let MediaPayload(buf) = tokio::time::timeout(timeout, rx.recv())
        .await
        .expect("timed out waiting for fresh audio payload")
        .expect("audio_rx closed");
    let (kind, _, _, data) = MediaPayload::decode(&buf).unwrap();
    assert_eq!(kind, MediaKind::Audio);
    assert!(!data.is_empty());
}

async fn verify_post_config_frames(
    cmd_tx: &mpsc::Sender<ConnectionCommand>,
    video_rx: &mut mpsc::Receiver<MediaPayload>,
    last_pli: &mut Option<tokio::time::Instant>,
    require_delta: bool,
) {
    // Respect both client 250ms and server 350ms PliThrottler cooldowns first,
    // then drain any stale pre-PLI frames immediately before sending RequestKeyframe.
    const PLI_COOLDOWN: Duration = Duration::from_millis(380);
    if let Some(prev) = *last_pli {
        let elapsed = tokio::time::Instant::now().saturating_duration_since(prev);
        if elapsed < PLI_COOLDOWN {
            tokio::time::sleep(PLI_COOLDOWN - elapsed).await;
        }
    }
    while video_rx.try_recv().is_ok() {}
    *last_pli = Some(tokio::time::Instant::now());
    cmd_tx
        .send(ConnectionCommand::RequestKeyframe(
            KeyframeReason::DecoderReset,
        ))
        .await
        .unwrap();
    recv_fresh_video(video_rx, Duration::from_secs(5), FrameExpectation::Keyframe).await;
    if require_delta {
        recv_fresh_video(video_rx, Duration::from_secs(5), FrameExpectation::Delta).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hardware_pty_midstream_parameter_changes_propagate_to_live_viewer() {
    let reg = EncoderRegistry::discover().unwrap();
    let supported = reg.supported_codecs();
    if supported.is_empty() {
        return;
    }
    let initial_codec = if reg.has_codec(VideoCodec::H264) {
        VideoCodec::H264
    } else {
        supported[0]
    };
    let initial_enc = reg.resolve(initial_codec, None);
    let initial_enc_rc_count = initial_enc.map(|e| e.rate_control_modes.len()).unwrap_or(0);
    let initial_rc = initial_enc
        .map(|e| e.effective_rate_control(RateControlMode::Cbr))
        .unwrap_or(RateControlMode::Cbr);

    let ticket_file = temp_ticket_path("midstream");
    let _ = fs::remove_file(&ticket_file);
    let ticket_str = ticket_file.to_string_lossy().into_owned();

    let sess = PtySession::spawn(
        &[
            "--synthetic",
            "--no-relays",
            "--codec",
            initial_codec.config_key(),
            "--width",
            "1280",
            "--height",
            "720",
            "--fps",
            "30",
            "--bitrate-mode",
            "abr",
            "--start-bitrate",
            "6000",
            "--min-bitrate",
            "1500",
            "--max-bitrate",
            "14000",
            "--ticket-file",
            &ticket_str,
        ],
        ticket_file,
        120,
        36,
    );

    let ticket = sess.wait_for_ticket_async(Duration::from_secs(10)).await;
    sess.wait_for_output_since_async(0, "Controls", Duration::from_secs(5))
        .await;

    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (event_tx, mut event_rx) = mpsc::channel(128);
    let (video_tx, mut video_rx) = mpsc::channel(32);
    let (audio_tx, mut audio_rx) = mpsc::channel(32);
    let viewer_task = tokio::spawn(iroh_client::run_receiver_session(
        SessionOptions {
            ticket: ticket.encode(),
            viewer_name: Some("MidstreamViewer".into()),
            supported_video: supported.clone(),
            supported_audio: vec![AudioCodec::Opus],
            use_relays: false,
        },
        cmd_rx,
        event_tx,
        MediaChannels { video_tx, audio_tx },
    ));

    wait_viewer_event(&mut event_rx, Duration::from_secs(8), "connected", |ev| {
        matches!(
            ev,
            ClientEvent::Status {
                state: "connected",
                ..
            }
        )
        .then_some(())
    })
    .await;
    let mut last_pli = Some(tokio::time::Instant::now());
    let init_vcfg: VideoConfig = wait_viewer_event(
        &mut event_rx,
        Duration::from_secs(8),
        "initial VideoConfig",
        |ev| match ev {
            ClientEvent::VideoConfig(c)
                if c.codec == initial_codec
                    && c.width == 1280
                    && c.height == 720
                    && c.fps == 30 =>
            {
                Some(c)
            }
            _ => None,
        },
    )
    .await;
    assert_eq!(init_vcfg.codec, initial_codec);
    recv_fresh_video(
        &mut video_rx,
        Duration::from_secs(5),
        FrameExpectation::Keyframe,
    )
    .await;
    recv_fresh_audio(&mut audio_rx, Duration::from_secs(5)).await;
    sess.wait_for_output_since_async(0, "MidstreamViewer", Duration::from_secs(5))
        .await;

    // 1. Audio mute -> unmute.
    sess.send_bytes_async(b"m").await;
    wait_viewer_event(&mut event_rx, Duration::from_secs(5), "audio muted", |ev| {
        matches!(ev, ClientEvent::AudioConfig(None)).then_some(())
    })
    .await;
    while audio_rx.try_recv().is_ok() {}
    sess.send_bytes_async(b"m").await;
    wait_viewer_event(
        &mut event_rx,
        Duration::from_secs(5),
        "audio unmuted",
        |ev| matches!(ev, ClientEvent::AudioConfig(Some(_))).then_some(()),
    )
    .await;
    recv_fresh_audio(&mut audio_rx, Duration::from_secs(5)).await;

    // 2. Bitrate mode ABR -> Fixed & Fixed bitrate 4200 kbps (row 0 -> 5 -> 6).
    sess.send_bytes_async(b"jjjjj").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    sess.send_bytes_async(b"+").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    sess.send_bytes_async(b"j").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let off_br_modal = sess.output_len();
    sess.send_bytes_async(b"\r").await;
    sess.wait_for_output_since_async(
        off_br_modal,
        "Set Fixed Video Bitrate",
        Duration::from_secs(5),
    )
    .await;
    sess.send_bytes_async(&[0x7f; 8]).await;
    sess.send_bytes_async(b"4200\r").await;
    wait_viewer_event(
        &mut event_rx,
        Duration::from_secs(6),
        "fixed bitrate 4200 kbps",
        |ev| match ev {
            ClientEvent::Stats {
                host_bitrate_kbps: 4_200,
                ..
            } => Some(()),
            _ => None,
        },
    )
    .await;
    while video_rx.try_recv().is_ok() {}
    recv_fresh_video(&mut video_rx, Duration::from_secs(5), FrameExpectation::Any).await;

    // 3. Resolution 1280x720 -> 640x360 (row 6 -> 7).
    sess.send_bytes_async(b"j").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let off_res1 = sess.output_len();
    sess.send_bytes_async(b"\r").await;
    sess.wait_for_output_since_async(off_res1, "Set Max Resolution Cap", Duration::from_secs(5))
        .await;
    sess.send_bytes_async(&[0x7f; 12]).await;
    sess.send_bytes_async(b"640x360\r").await;
    wait_viewer_event(
        &mut event_rx,
        Duration::from_secs(8),
        "VideoConfig 640x360@30",
        |ev| match ev {
            ClientEvent::VideoConfig(c) if c.width == 640 && c.height == 360 && c.fps == 30 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;
    verify_post_config_frames(&cmd_tx, &mut video_rx, &mut last_pli, true).await;

    // 4. Resolution 640x360 -> 1280x720 (still on row 7).
    let off_res2 = sess.output_len();
    sess.send_bytes_async(b"\r").await;
    sess.wait_for_output_since_async(off_res2, "Set Max Resolution Cap", Duration::from_secs(5))
        .await;
    sess.send_bytes_async(&[0x7f; 12]).await;
    sess.send_bytes_async(b"1280x720\r").await;
    wait_viewer_event(
        &mut event_rx,
        Duration::from_secs(8),
        "VideoConfig 1280x720@30",
        |ev| match ev {
            ClientEvent::VideoConfig(c) if c.width == 1280 && c.height == 720 && c.fps == 30 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;
    verify_post_config_frames(&cmd_tx, &mut video_rx, &mut last_pli, false).await;

    // 5. FPS 30 -> 60 (row 7 -> 8).
    sess.send_bytes_async(b"j").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    sess.send_bytes_async(b"+").await;
    wait_viewer_event(
        &mut event_rx,
        Duration::from_secs(8),
        "VideoConfig 1280x720@60",
        |ev| match ev {
            ClientEvent::VideoConfig(c) if c.width == 1280 && c.height == 720 && c.fps == 60 => {
                Some(())
            }
            _ => None,
        },
    )
    .await;
    verify_post_config_frames(&cmd_tx, &mut video_rx, &mut last_pli, false).await;

    // 6. Audio bitrate adjustment (row 8 -> 10: 128 -> 144 kbps).
    sess.send_bytes_async(b"jj").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    sess.send_bytes_async(b"+").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    while audio_rx.try_recv().is_ok() {}
    recv_fresh_audio(&mut audio_rx, Duration::from_secs(5)).await;

    // 7. Rate control cycle (row 10 -> 2), then SaveConfig to verify applied host state
    // deterministically (Ratatui's differential renderer does not re-emit unchanged cells).
    sess.send_bytes_async(b"kkkkkkkk").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    sess.send_bytes_async(b"+").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    sess.send_bytes_async(b"s").await;
    let saved = sess
        .wait_for_saved_config_async(Duration::from_secs(6))
        .await;
    assert_eq!(saved.audio_bitrate_bps, 144_000);
    assert_eq!(saved.bitrate_mode, BitrateMode::Fixed);
    assert_eq!(saved.fixed_bitrate_kbps, 4_200);
    assert_eq!(saved.max_width, 1280);
    assert_eq!(saved.max_height, 720);
    assert_eq!(saved.fps, 60);
    if initial_enc_rc_count > 1 {
        assert_ne!(saved.rate_control, initial_rc);
    }
    while video_rx.try_recv().is_ok() {}
    recv_fresh_video(&mut video_rx, Duration::from_secs(5), FrameExpectation::Any).await;

    // 8. Codec switch (row 2 -> 0) when >= 2 codecs are available.
    if supported.len() >= 2 {
        sess.send_bytes_async(b"kk").await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        sess.send_bytes_async(b"+").await;
        let switched = wait_viewer_event(
            &mut event_rx,
            Duration::from_secs(8),
            "codec switch VideoConfig",
            |ev| match ev {
                ClientEvent::VideoConfig(c) if c.codec != initial_codec => Some(c),
                _ => None,
            },
        )
        .await;
        assert_ne!(switched.codec, initial_codec);
        // Exercise receiver-initiated PLI recovery (not host-side `f`).
        verify_post_config_frames(&cmd_tx, &mut video_rx, &mut last_pli, true).await;
    }

    let _ = cmd_tx.send(ConnectionCommand::Disconnect).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), viewer_task).await;

    sess.send_bytes_async(b"q").await;
    let (status, out) = sess.wait_exit_async(Duration::from_secs(6)).await;
    assert!(status.success(), "expected exit 0, got {status:?}");
    assert!(out.contains("\x1b[?1000l"), "missing DisableMouseCapture");
    assert!(out.contains("\x1b[?25h"), "missing cursor Show");
    assert!(out.contains("\x1b[?1049l"), "missing LeaveAlternateScreen");
}
