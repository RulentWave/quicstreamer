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

use qs_proto::SessionTicket;
use qs_sender::encoder::EncoderRegistry;

struct PtySession {
    master: OwnedFd,
    child: Child,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
    ticket_file: PathBuf,
}

impl PtySession {
    fn spawn(args: &[&str], ticket_file: PathBuf, cols: u16, rows: u16) -> Self {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());

        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
        let slave_in = slave.try_clone().unwrap();
        let slave_out = slave.try_clone().unwrap();
        let slave_err = slave;
        let slave_raw = slave_out.as_raw_fd();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_quicstreamer-host"));
        cmd.args(args)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));

        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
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
        }
    }

    fn send_bytes(&self, bytes: &[u8]) {
        let mut f = fs::File::from(self.master.try_clone().unwrap());
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
    }

    fn captured_text(&self) -> String {
        let guard = self.output.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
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

    fn wait_for_output(&self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.captured_text().contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} in PTY output:\n{}",
                self.captured_text()
            );
            thread::sleep(Duration::from_millis(50));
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
                panic!(
                    "child did not exit within {timeout:?}; captured PTY:\n{}",
                    self.captured_text()
                );
            }
            thread::sleep(Duration::from_millis(40));
        }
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
        let _ = fs::remove_file(&self.ticket_file);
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
