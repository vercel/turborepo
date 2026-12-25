//! Turborepo's output library. Renders a run's output as a stream and includes
//! a `ColorSelector` that lets multiple concurrent resources get an assigned
//! color.

mod color_selector;
mod terminal_sink;

pub use crate::{
    color_selector::ColorSelector,
    terminal_sink::{ScreenGuard, TerminalSink, has_bare_lf, normalize_newlines},
};
