use ratatui::style::{Color, Modifier, Style};

use crate::terminal::{CellStyle, StyleColor};

fn resolve_color(color: StyleColor) -> Option<Color> {
    match color {
        StyleColor::None => None,
        StyleColor::Palette(index) => Some(Color::Indexed(index)),
        StyleColor::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

pub(crate) fn style(style: &CellStyle) -> Style {
    let mut result = Style::default();

    if let Some(fg) = resolve_color(style.fg) {
        result = result.fg(fg);
    }
    if let Some(bg) = resolve_color(style.bg) {
        result = result.bg(bg);
    }

    let mut mods = Modifier::empty();
    if style.bold {
        mods |= Modifier::BOLD;
    }
    if style.italic {
        mods |= Modifier::ITALIC;
    }
    if style.faint {
        mods |= Modifier::DIM;
    }
    if style.blink {
        mods |= Modifier::SLOW_BLINK;
    }
    if style.inverse {
        mods |= Modifier::REVERSED;
    }
    if style.invisible {
        mods |= Modifier::HIDDEN;
    }
    if style.strikethrough {
        mods |= Modifier::CROSSED_OUT;
    }
    if style.underline {
        mods |= Modifier::UNDERLINED;
    }

    result.add_modifier(mods)
}
