//! The interactive full-screen view of a run: its task panes, key bindings,
//! and the sink that feeds it.

mod app;
mod clipboard;
mod debouncer;
pub mod event;
#[cfg(test)]
mod event_invariants_test;
mod handle;
mod input;
mod keymap;
mod log_panel;
mod pane;
pub mod panic_handler;
mod popup;
mod preferences;
mod run;
mod scroll;
mod search;
mod size;
mod spinner;
mod table;
mod task;
mod term_output;
mod tui_sink;
mod update;
mod view;

use clipboard::copy_to_clipboard;
use debouncer::Debouncer;
use event::{Event, TaskResult};
use handle::AppReceiver;
pub use handle::TuiSender;
use input::InputOptions;
pub use panic_handler::restore_terminal_best_effort;
pub use run::{spawn_run_app, terminal_big_enough};
use size::SizeInfo;
use term_output::TerminalOutput;
pub use tui_sink::TuiSink;

const PANE_LEFT_PADDING_WITH_SIDEBAR: u16 = 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Failed to send event to TUI: {0}")]
    Mpsc(String),
    #[error("No task found with name '{name}'.")]
    TaskNotFound { name: String },
    #[error("No task at index {index} (only {len} tasks)")]
    TaskNotFoundIndex { index: usize, len: usize },
    #[error("Unable to write to stdin for '{name}': {e}")]
    Stdin { name: String, e: std::io::Error },
    #[error(transparent)]
    Io(turbopath::IoError),
    #[error("Unable to persist preferences.")]
    Preferences(#[from] preferences::Error),
    #[error(transparent)]
    Ghostty(#[from] turborepo_ghostty::Error),
    #[error("Failed to spawn TUI thread: {0}")]
    ThreadSpawn(std::io::Error),
    #[error("TUI thread exited unexpectedly")]
    ThreadJoin,
    #[error("Terminal screen is already owned by another TUI instance")]
    ScreenAlreadyOwned,
}
