#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::*;

#[test]
fn enter_command_order_enters_alt_screen_clears_and_never_queries_cursor() {
    let mut buf = Vec::new();
    write_enter_commands(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf);
    let enter_alt = text.find("\x1b[?1049h").expect("enter alternate screen");
    let mouse_on = text.find("\x1b[?1000h").expect("enable mouse capture");
    let clear_all = text.find("\x1b[2J").expect("clear all");
    let move_origin = text.find("\x1b[1;1H").expect("move cursor to origin");
    assert!(enter_alt < mouse_on);
    assert!(mouse_on < clear_all);
    assert!(clear_all < move_origin);
    assert!(!text.contains("\x1b[6n"), "must not emit DSR cursor query");
}

#[test]
fn restore_command_order_disables_mouse_shows_cursor_then_leaves_alt_screen() {
    let mut buf = Vec::new();
    write_restore_commands(&mut buf).unwrap();
    let text = String::from_utf8_lossy(&buf);
    let mouse_off = text.find("\x1b[?1000l").expect("disable mouse capture");
    let show_cursor = text.find("\x1b[?25h").expect("show cursor");
    let leave_alt = text.find("\x1b[?1049l").expect("leave alternate screen");
    assert!(mouse_off < show_cursor);
    assert!(show_cursor < leave_alt);
}

#[test]
fn forward_event_does_not_block_when_channel_is_full_and_stop_flag_is_set() {
    let (tx, _rx) = mpsc::channel(2);
    let stop = AtomicBool::new(false);
    let key_ev = Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(forward_event(&tx, key_ev.clone(), &stop));
    assert!(forward_event(&tx, key_ev.clone(), &stop));
    stop.store(true, Ordering::Release);
    let t0 = Instant::now();
    assert!(!forward_event(&tx, key_ev, &stop));
    assert!(t0.elapsed() < Duration::from_millis(50));
}

#[test]
fn run_panic_restore_signals_stop_and_runs_once() {
    let hook_active = AtomicBool::new(true);
    let stop_flag = AtomicBool::new(false);
    let mut calls = 0u32;
    run_panic_restore(&hook_active, &stop_flag, || calls += 1);
    assert_eq!(calls, 1);
    assert!(!hook_active.load(Ordering::Acquire));
    assert!(stop_flag.load(Ordering::Acquire));
    run_panic_restore(&hook_active, &stop_flag, || calls += 1);
    assert_eq!(calls, 1);

    // [TUI-9] Only the owning TUI thread triggers panic restoration.
    let main_id = std::thread::current().id();
    assert!(should_restore_on_panic(main_id, main_id));
    let other_id = std::thread::spawn(|| std::thread::current().id())
        .join()
        .unwrap();
    assert!(!should_restore_on_panic(main_id, other_id));

    // [TUI-12] is_droppable_event distinguishes mouse motion/drag vs key/click events.
    let key_ev = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
    assert!(!is_droppable_event(&key_ev));
    let move_ev = Event::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Moved,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });
    assert!(is_droppable_event(&move_ev));
    let drag_ev = Event::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Drag(ratatui::crossterm::event::MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    assert!(is_droppable_event(&drag_ev));
    let down_ev = Event::Mouse(ratatui::crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    assert!(!is_droppable_event(&down_ev));
}
