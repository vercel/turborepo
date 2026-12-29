use std::{io::Error as IOError, string::FromUtf8Error};

use console::style;
use thiserror::Error as ThisError;

pub(crate) enum BorderAlignment {
    Divider,
    Top,
    Bottom,
}

pub(crate) enum Layout {
    Unknown,
    Small,
    Medium,
    Large,
}

const TOP_LEFT: &str = "╭";
const TOP_RIGHT: &str = "╮";
const BOTTOM_LEFT: &str = "╰";
const BOTTOM_RIGHT: &str = "╯";
const HORIZONTAL: &str = "─";
const VERTICAL: &str = "│";
const SPACE: &str = " ";

#[derive(ThisError, Debug)]
pub enum GetDisplayLengthError {
    #[error("Could not strip ANSI escape codes from string")]
    StripError {
        operation: &'static str,
        #[source]
        source: IOError,
    },
    #[error("Could not convert to string")]
    ConvertError(#[from] FromUtf8Error),
}

pub(crate) fn x_border(width: usize, position: BorderAlignment) {
    let border = match position {
        BorderAlignment::Top => {
            format!("{}{}{}", TOP_LEFT, HORIZONTAL.repeat(width), TOP_RIGHT)
        }
        BorderAlignment::Bottom => {
            format!(
                "{}{}{}",
                BOTTOM_LEFT,
                HORIZONTAL.repeat(width),
                BOTTOM_RIGHT
            )
        }
        BorderAlignment::Divider => HORIZONTAL.repeat(width),
    };
    turborepo_stdio::stdoutln!("{}", style(border).yellow())
}

pub(crate) fn render_message(
    layout: Layout,
    width: usize,
    lines: Vec<&str>,
    lines_display_width: Vec<usize>,
    full_message_width: usize,
) {
    match layout {
        Layout::Unknown => {
            for line in lines.iter() {
                turborepo_stdio::stdoutln!("{line}");
            }
        }

        Layout::Small => {
            x_border(width, BorderAlignment::Divider);
            for (line, line_display_width) in lines.iter().zip(lines_display_width.iter()) {
                if *line_display_width == 0 {
                    turborepo_stdio::stdoutln!("{}", SPACE.repeat(width));
                } else {
                    turborepo_stdio::stdoutln!("{line}");
                }
            }
            x_border(width, BorderAlignment::Divider);
        }

        Layout::Medium => {
            x_border(width, BorderAlignment::Divider);
            for (line, line_display_width) in lines.iter().zip(lines_display_width.iter()) {
                if *line_display_width == 0 {
                    turborepo_stdio::stdoutln!("{}", SPACE.repeat(width));
                } else {
                    let line_padding = (width - line_display_width) / 2;
                    let line_padding_remainder = width - (line_padding * 2) - line_display_width;
                    turborepo_stdio::stdoutln!(
                        "{}{}{}",
                        SPACE.repeat(line_padding),
                        line,
                        SPACE.repeat(line_padding + line_padding_remainder),
                    );
                }
            }
            x_border(width, BorderAlignment::Divider);
        }

        Layout::Large => {
            x_border(full_message_width, BorderAlignment::Top);
            for (line, line_display_width) in lines.iter().zip(lines_display_width.iter()) {
                if *line_display_width == 0 {
                    turborepo_stdio::stdoutln!(
                        "{}{}{}",
                        style(VERTICAL).yellow(),
                        SPACE.repeat(full_message_width),
                        style(VERTICAL).yellow()
                    );
                } else {
                    let line_padding = (full_message_width - line_display_width) / 2;
                    let line_padding_remainder =
                        full_message_width - (line_padding * 2) - line_display_width;
                    turborepo_stdio::stdoutln!(
                        "{}{}{}{}{}",
                        style(VERTICAL).yellow(),
                        SPACE.repeat(line_padding),
                        line,
                        SPACE.repeat(line_padding + line_padding_remainder),
                        style(VERTICAL).yellow()
                    );
                }
            }
            x_border(full_message_width, BorderAlignment::Bottom);
        }
    }
}
