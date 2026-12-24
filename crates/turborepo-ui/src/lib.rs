//! Turborepo's output library. Renders a run's output as a stream, writes task
//! log files, and includes a `ColorSelector` that lets multiple concurrent
//! resources get an assigned color.

mod color_selector;
mod logs;
mod terminal_sink;

use thiserror::Error;

pub use crate::{
    color_selector::ColorSelector,
    logs::{LogWriter, replay_logs},
    terminal_sink::{ScreenGuard, TerminalSink, has_bare_lf, normalize_newlines},
};

#[derive(Debug, Error)]
pub enum Error {
    #[error("Cannot read logs: {0}")]
    CannotReadLogs(#[source] std::io::Error),
    #[error("Cannot write logs: {0}")]
    CannotWriteLogs(#[source] std::io::Error),
}
