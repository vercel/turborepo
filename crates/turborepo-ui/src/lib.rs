//! Turborepo's terminal UI library. Renders a run's output as a stream, writes
//! task log files, and shows the TUI. Includes a `ColorSelector` that lets
//! multiple concurrent resources get an assigned color.

mod color_selector;
#[cfg(feature = "tui")]
mod log_sinks;
mod logs;
#[cfg(feature = "tui")]
pub mod sender;
mod terminal_sink;
#[cfg(feature = "tui")]
pub mod tui;
#[cfg(feature = "tui")]
mod tui_sink;

use thiserror::Error;

pub use crate::{
    color_selector::ColorSelector,
    logs::{LogWriter, replay_logs},
    terminal_sink::{ScreenGuard, TerminalSink},
};
#[cfg(feature = "tui")]
pub use crate::{
    log_sinks::LogSinks,
    tui::{TaskTable, TerminalPane, panic_handler::restore_terminal_best_effort},
    tui_sink::TuiSink,
};

// Re-export documentation for panic handler integration:
//
// ## Panic Recovery
//
// The [`restore_terminal_best_effort`] function should be called from your
// panic handler if using the TUI. It will restore terminal state (raw mode,
// alternate screen, mouse capture) only if the TUI was active, making panic
// messages visible. This is a best-effort operation that ignores all errors
// since we're already in a panic context.
//
// Example usage in a panic handler:
// ```ignore
// pub fn panic_handler(panic_info: &std::panic::PanicHookInfo) {
//     // Restore terminal first so panic message is visible
//     turborepo_ui::restore_terminal_best_effort();
//     // ... rest of panic handling
// }
// ```

#[derive(Debug, Error)]
pub enum Error {
    #[cfg(feature = "tui")]
    #[error(transparent)]
    Tui(#[from] tui::Error),
    #[error("Cannot read logs: {0}")]
    CannotReadLogs(#[source] std::io::Error),
    #[error("Cannot write logs: {0}")]
    CannotWriteLogs(#[source] std::io::Error),
}
