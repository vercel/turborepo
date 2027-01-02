use std::io;

use console::{Key, Term};

fn not_terminal() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "not a terminal")
}

fn canceled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "canceled")
}

pub(crate) fn confirm(prompt: &str, default: Option<bool>) -> io::Result<bool> {
    let term = Term::stderr();
    if !term.is_term() {
        return Err(not_terminal());
    }
    let hint = match default {
        None => "[y/n]",
        Some(true) => "[Y/n]",
        Some(false) => "[y/N]",
    };
    term.write_str(&format!("{prompt} {hint} "))?;
    term.flush()?;
    loop {
        let value = match term.read_key()? {
            Key::Char('y' | 'Y') => true,
            Key::Char('n' | 'N') => false,
            Key::Enter => match default {
                Some(value) => value,
                None => continue,
            },
            Key::Escape | Key::CtrlC => {
                term.clear_line()?;
                return Err(canceled());
            }
            _ => continue,
        };
        term.clear_line()?;
        term.write_line(&format!("{prompt}: {}", if value { "yes" } else { "no" }))?;
        term.flush()?;
        return Ok(value);
    }
}

pub(crate) fn input(prompt: &str) -> io::Result<String> {
    let term = Term::stderr();
    if !term.is_term() {
        return Err(not_terminal());
    }
    loop {
        term.write_str(&format!("{prompt}: "))?;
        term.flush()?;
        let value = term.read_line()?;
        term.move_cursor_up(1)?;
        term.clear_line()?;
        if !value.is_empty() {
            term.write_line(&format!("{prompt}: {value}"))?;
            term.flush()?;
            return Ok(value);
        }
    }
}

pub(crate) fn password(prompt: &str) -> io::Result<String> {
    let term = Term::stderr();
    if !term.is_term() {
        return Err(not_terminal());
    }
    loop {
        term.write_str(&format!("{prompt}: "))?;
        term.flush()?;
        let value = term.read_secure_line()?;
        term.move_cursor_up(1)?;
        term.clear_line()?;
        if !value.is_empty() {
            term.write_line(&format!("{prompt}: ********"))?;
            term.flush()?;
            return Ok(value);
        }
    }
}

pub(crate) fn select(prompt: &str, items: &[&str], default: usize) -> io::Result<usize> {
    menu(prompt, items, default, false)
}

#[cfg(not(test))]
pub(crate) fn fuzzy_select(prompt: &str, items: &[&str], default: usize) -> io::Result<usize> {
    menu(prompt, items, default, true)
}

fn menu(prompt: &str, items: &[&str], default: usize, filter: bool) -> io::Result<usize> {
    let term = Term::stderr();
    if !term.is_term() {
        return Err(not_terminal());
    }
    if items.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty list of items",
        ));
    }
    let mut query = String::new();
    let mut cursor = default.min(items.len() - 1);
    loop {
        let matches = if filter {
            filtered(items, &query)
        } else {
            (0..items.len()).collect::<Vec<_>>()
        };
        if cursor >= matches.len() {
            cursor = matches.len().saturating_sub(1);
        }
        let (terminal_rows, terminal_columns) = term.size();
        let max_rows = usize::from(terminal_rows).saturating_sub(2).max(1);
        let width = usize::from(terminal_columns.max(1));
        let start = cursor.saturating_sub(max_rows - 1);
        let header = if filter {
            format!("{prompt} {query}")
        } else {
            format!("{prompt}:")
        };
        term.write_line(&header)?;
        let mut lines = wrapped_rows(&header, width);
        for (row, index) in matches.iter().enumerate().skip(start).take(max_rows) {
            let marker = if row == cursor { ">" } else { " " };
            let line = format!("{marker} {}", items[*index]);
            term.write_line(&line)?;
            lines += wrapped_rows(&line, width);
        }
        if matches.is_empty() {
            let line = "  No matches";
            term.write_line(line)?;
            lines += wrapped_rows(line, width);
        }
        term.flush()?;
        let key = term.read_key()?;
        term.clear_last_lines(lines)?;
        match key {
            Key::ArrowDown | Key::Tab if !matches.is_empty() => {
                cursor = (cursor + 1) % matches.len();
            }
            Key::Char('j') if !filter && !matches.is_empty() => {
                cursor = (cursor + 1) % matches.len();
            }
            Key::ArrowUp | Key::BackTab if !matches.is_empty() => {
                cursor = (cursor + matches.len() - 1) % matches.len();
            }
            Key::Char('k') if !filter && !matches.is_empty() => {
                cursor = (cursor + matches.len() - 1) % matches.len();
            }
            Key::Enter | Key::Char(' ') if !filter && !matches.is_empty() => {
                return finish(&term, prompt, items, matches[cursor]);
            }
            Key::Enter if filter && !matches.is_empty() => {
                return finish(&term, prompt, items, matches[cursor]);
            }
            Key::Escape | Key::CtrlC => return Err(canceled()),
            Key::Backspace if filter => {
                query.pop();
                cursor = 0;
            }
            Key::Char(c) if filter && !c.is_ascii_control() => {
                query.push(c);
                cursor = 0;
            }
            _ => {}
        }
    }
}

/// Number of physical terminal rows `text` occupies at `width` columns.
fn wrapped_rows(text: &str, width: usize) -> usize {
    let width = width.max(1);
    text.split('\n')
        .map(|line| {
            let line_width = console::measure_text_width(line);
            line_width.div_ceil(width).max(1)
        })
        .sum()
}

fn finish(term: &Term, prompt: &str, items: &[&str], index: usize) -> io::Result<usize> {
    term.write_line(&format!("{prompt}: {}", items[index]))?;
    term.flush()?;
    Ok(index)
}

fn filtered(items: &[&str], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    let needle = query.to_lowercase();
    let mut scored = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| fuzzy_score(&item.to_lowercase(), &needle).map(|s| (index, s)))
        .collect::<Vec<_>>();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.into_iter().map(|(index, _)| index).collect()
}

fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    if let Some(position) = haystack.find(needle) {
        return Some(1000 - i32::try_from(position).unwrap_or(1000));
    }
    let mut chars = haystack.char_indices();
    let mut last = None;
    let mut score = 0;
    for wanted in needle.chars() {
        let mut found = false;
        for (index, candidate) in chars.by_ref() {
            if candidate == wanted {
                score += 1;
                if last.is_some_and(|previous| index == previous + 1) {
                    score += 5;
                }
                last = Some(index);
                found = true;
                break;
            }
        }
        if !found {
            return None;
        }
    }
    Some(score)
}

#[cfg(test)]
mod tests {
    use super::wrapped_rows;

    #[test]
    fn wrapped_rows_counts_physical_rows() {
        assert_eq!(wrapped_rows("", 80), 1);
        assert_eq!(wrapped_rows("short", 80), 1);
        assert_eq!(wrapped_rows(&"a".repeat(80), 80), 1);
        assert_eq!(wrapped_rows(&"a".repeat(81), 80), 2);
        assert_eq!(wrapped_rows("first\nsecond", 80), 2);
        assert_eq!(wrapped_rows(&format!("{}\nsecond", "a".repeat(81)), 80), 3);
        assert_eq!(wrapped_rows("abcdef", 4), 2);

        let styled = console::Style::new()
            .force_styling(true)
            .bold()
            .apply_to("a".repeat(81))
            .to_string();
        assert!(styled.contains('\x1b'));
        assert_eq!(wrapped_rows(&styled, 80), 2);
    }
}
