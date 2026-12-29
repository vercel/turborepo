//! Terminal state tracking for panic recovery.
//!
//! This module provides a mechanism to track whether the TUI has modified
//! terminal state (raw mode, alternate screen, mouse capture), so that the
//! panic handler can restore the terminal only when necessary.

use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
};

/// Global flag indicating whether the TUI has been started and terminal state
/// has been modified. This is set to true when the TUI enters alternate screen
/// and raw mode, and set to false when cleanup completes.
static TUI_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Global flag indicating whether mouse capture was enabled.
/// On Windows, we must only call DisableMouseCapture if EnableMouseCapture
/// was called first, because crossterm requires the original console mode
/// to be saved before it can be restored.
static MOUSE_CAPTURE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Global flag indicating whether raw mode is currently enabled.
///
/// Raw mode is decoupled from the alternate screen: while the user can
/// toggle between the TUI (alternate screen) and streamed logs (main
/// screen), raw mode stays enabled the whole time so the toggle hotkey
/// remains catchable. The panic handler therefore tracks raw mode
/// separately from `TUI_ACTIVE` so it can restore it even when a panic
/// happens while streaming (i.e. when the TUI is not active).
static RAW_MODE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Mark the TUI as active. Call this after entering raw mode and alternate
/// screen.
pub fn set_tui_active() {
    TUI_ACTIVE.store(true, Ordering::SeqCst);
}

/// Mark the TUI as inactive. Call this after cleanup completes.
pub fn set_tui_inactive() {
    TUI_ACTIVE.store(false, Ordering::SeqCst);
}

/// Check if the TUI is currently active.
pub fn is_tui_active() -> bool {
    TUI_ACTIVE.load(Ordering::SeqCst)
}

/// Mark that mouse capture has been enabled.
pub fn set_mouse_capture_enabled() {
    MOUSE_CAPTURE_ENABLED.store(true, Ordering::SeqCst);
}

/// Mark that mouse capture has been disabled.
pub fn set_mouse_capture_disabled() {
    MOUSE_CAPTURE_ENABLED.store(false, Ordering::SeqCst);
}

/// Check if mouse capture is currently enabled.
pub fn is_mouse_capture_enabled() -> bool {
    MOUSE_CAPTURE_ENABLED.load(Ordering::SeqCst)
}

/// Mark that raw mode has been enabled. Call this once when the render
/// loop first takes ownership of terminal input.
pub fn set_raw_mode_enabled() {
    RAW_MODE_ENABLED.store(true, Ordering::SeqCst);
}

/// Mark that raw mode has been disabled. Call this once during final
/// cleanup.
pub fn set_raw_mode_disabled() {
    RAW_MODE_ENABLED.store(false, Ordering::SeqCst);
}

/// Attempts to restore terminal to a sane state if the TUI was active.
///
/// This is called from the panic handler, and as a last-resort safety net
/// when normal TUI cleanup fails (e.g. racy shutdown while the terminal is
/// going away). It is best-effort:
/// - Only runs if terminal state is still marked as modified
/// - Ignores all errors
/// - Uses raw escape sequences to minimize risk of additional panics
///
/// Returns `true` if restoration was attempted, `false` if there was nothing
/// to restore.
pub fn restore_terminal_best_effort() -> bool {
    let tui_active = TUI_ACTIVE.load(Ordering::SeqCst);
    let raw_mode_enabled = RAW_MODE_ENABLED.load(Ordering::SeqCst);

    if !tui_active && !raw_mode_enabled {
        return false;
    }

    let mut stdout = turborepo_stdio::stdout();

    if tui_active {
        // CSI ? 1000 l - Disable normal mouse tracking
        // CSI ? 1002 l - Disable button event mouse tracking
        // CSI ? 1003 l - Disable any event mouse tracking
        // CSI ? 1006 l - Disable SGR extended mouse mode
        let _ = stdout.write_all(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l");

        // Leave alternate screen (CSI ? 1049 l)
        let _ = stdout.write_all(b"\x1b[?1049l");

        // Show cursor (CSI ? 25 h)
        let _ = stdout.write_all(b"\x1b[?25h");

        // Reset all attributes (SGR 0)
        let _ = stdout.write_all(b"\x1b[0m");

        let _ = stdout.flush();
    }

    if raw_mode_enabled {
        let _ = crossterm::terminal::disable_raw_mode();
    }

    true
}

#[cfg(test)]
mod test {
    use serial_test::serial;

    use super::*;

    #[test]
    #[serial]
    fn test_tui_active_flag() {
        set_tui_inactive();
        assert!(!is_tui_active());

        set_tui_active();
        assert!(is_tui_active());

        set_tui_inactive();
        assert!(!is_tui_active());
    }

    #[test]
    #[serial]
    fn test_mouse_capture_flag() {
        set_mouse_capture_disabled();
        assert!(!is_mouse_capture_enabled());

        set_mouse_capture_enabled();
        assert!(is_mouse_capture_enabled());

        set_mouse_capture_disabled();
        assert!(!is_mouse_capture_enabled());
    }

    #[test]
    #[serial]
    fn test_restore_skipped_when_inactive() {
        set_tui_inactive();
        set_raw_mode_disabled();

        assert!(!restore_terminal_best_effort());
    }

    #[test]
    #[serial]
    fn test_restore_runs_when_only_raw_mode() {
        set_tui_inactive();
        set_raw_mode_enabled();

        assert!(restore_terminal_best_effort());

        set_raw_mode_disabled();
    }

    #[test]
    #[serial]
    fn test_restore_runs_when_active() {
        set_tui_active();

        assert!(restore_terminal_best_effort());

        set_tui_inactive();
    }
}
