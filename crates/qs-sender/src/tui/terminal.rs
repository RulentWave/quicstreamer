use std::io::{self, Stdout};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::{
    cursor,
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, MouseEventKind},
    execute,
    terminal::{
        Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
        enable_raw_mode,
    },
};
use tokio::sync::mpsc;

pub struct TerminalGuard {
    pub terminal: Terminal<CrosstermBackend<Stdout>>,
    stop_flag: Arc<AtomicBool>,
    hook_active: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
    restored: bool,
}

/// Enters the alternate screen, enables mouse capture, and clears to origin
/// without issuing a DSR cursor-position query (`\x1b[6n`).
fn write_enter_commands<W: io::Write>(out: &mut W) -> io::Result<()> {
    execute!(
        out,
        EnterAlternateScreen,
        EnableMouseCapture,
        Clear(ClearType::All),
        cursor::MoveTo(0, 0),
    )?;
    out.flush()
}

/// Executes terminal teardown commands in safe order:
/// disable mouse capture -> show cursor -> leave alternate screen.
fn write_restore_commands<W: io::Write>(out: &mut W) -> io::Result<()> {
    execute!(out, DisableMouseCapture, cursor::Show, LeaveAlternateScreen)?;
    out.flush()
}

fn restore_terminal() {
    let mut out = io::stdout();
    let _ = write_restore_commands(&mut out);
    let _ = disable_raw_mode();
}

/// RAII rollback guard active only during `TerminalGuard::enter()`.
struct InitRollbackGuard {
    active: bool,
    hook_active: Option<Arc<AtomicBool>>,
}

impl Drop for InitRollbackGuard {
    fn drop(&mut self) {
        if self.active {
            if let Some(ref flag) = self.hook_active {
                flag.store(false, Ordering::Release);
            }
            restore_terminal();
        }
    }
}

fn is_droppable_event(ev: &Event) -> bool {
    matches!(
        ev,
        Event::Mouse(m) if matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Drag(_))
    )
}

/// Non-blocking bounded send that never deadlocks shutdown even when the receiver
/// channel is full and the consumer has stopped draining.
fn forward_event(tx: &mpsc::Sender<Event>, ev: Event, stop_flag: &AtomicBool) -> bool {
    match tx.try_send(ev) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(pending)) => {
            if is_droppable_event(&pending) {
                return true;
            }
            let deadline = Instant::now() + Duration::from_millis(25);
            let mut cur = pending;
            loop {
                if stop_flag.load(Ordering::Acquire) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
                match tx.try_send(cur) {
                    Ok(()) => return true,
                    Err(mpsc::error::TrySendError::Closed(_)) => return false,
                    Err(mpsc::error::TrySendError::Full(back)) => {
                        if Instant::now() >= deadline {
                            return true;
                        }
                        cur = back;
                    }
                }
            }
        }
    }
}

fn should_restore_on_panic(owner: std::thread::ThreadId, panicking: std::thread::ThreadId) -> bool {
    owner == panicking
}

fn run_panic_restore(hook_active: &AtomicBool, stop_flag: &AtomicBool, restore: impl FnOnce()) {
    if hook_active.swap(false, Ordering::AcqRel) {
        stop_flag.store(true, Ordering::Release);
        restore();
    }
}

impl TerminalGuard {
    pub fn enter() -> Result<(Self, mpsc::Receiver<Event>)> {
        enable_raw_mode()?;
        let mut rollback = InitRollbackGuard {
            active: true,
            hook_active: None,
        };

        let mut stdout = io::stdout();
        // Clear the alternate screen directly via crossterm because ratatui 0.30's
        // `Terminal::clear()` issues a DSR cursor-position query (`\x1b[6n`) that fails
        // on PTYs/terminals that do not answer DSR; `Terminal::new` already starts with
        // an empty back buffer.
        write_enter_commands(&mut stdout)?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let hook_active = Arc::new(AtomicBool::new(true));
        let hook_flag = Arc::clone(&hook_active);
        let stop_for_hook = Arc::clone(&stop_flag);
        rollback.hook_active = Some(Arc::clone(&hook_active));
        // `TerminalGuard::enter()` is called once on the pinned main/block_on thread.
        // Scoping panic restoration to that owner thread prevents caught worker-task
        // panics on Tokio's pool from tearing down the live TUI or stopping qs-tui-events.
        let owner_thread = std::thread::current().id();
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if should_restore_on_panic(owner_thread, std::thread::current().id()) {
                run_panic_restore(&hook_flag, &stop_for_hook, restore_terminal);
            }
            prev_hook(info);
        }));

        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;

        let stop_for_thread = Arc::clone(&stop_flag);
        let (tx, rx) = mpsc::channel(128);

        let reader_thread = std::thread::Builder::new()
            .name("qs-tui-events".into())
            .spawn(move || {
                while !stop_for_thread.load(Ordering::Acquire) {
                    match event::poll(Duration::from_millis(50)) {
                        Ok(true) => {
                            if let Ok(ev) = event::read()
                                && !forward_event(&tx, ev, &stop_for_thread)
                            {
                                break;
                            }
                        }
                        Ok(false) => {}
                        Err(_) => break,
                    }
                }
            })?;

        rollback.active = false;
        Ok((
            Self {
                terminal,
                stop_flag,
                hook_active,
                reader_thread: Some(reader_thread),
                restored: false,
            },
            rx,
        ))
    }

    pub fn restore(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        self.hook_active.store(false, Ordering::Release);
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        let _ = self.terminal.show_cursor();
        restore_terminal();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
mod tests;
