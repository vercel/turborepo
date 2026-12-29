//! Compact formatting-preserving TOML edits.
//!
//! The crate validates documents with `toml` and applies edits directly to the
//! original text, so untouched tables, comments, and whitespace stay byte for
//! byte identical.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::ops::Range;

use toml::{Table, Value};

/// A parsed TOML document whose edits preserve the original text.
pub struct TomlEditor {
    text: String,
}

/// One element of a top-level array of tables with its original source block.
pub struct ArrayTable {
    pub table: Table,
    pub raw: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Table,
    ArrayTable,
}

struct Section {
    kind: SectionKind,
    path: Vec<String>,
    start: usize,
    body_start: usize,
    body_end: usize,
}

#[derive(Clone)]
struct Entry {
    section: usize,
    key: Vec<String>,
    line_start: usize,
    key_start: usize,
    value_start: usize,
    value_end: usize,
    line_end: usize,
}

struct Document {
    sections: Vec<Section>,
    entries: Vec<Entry>,
}

impl TomlEditor {
    pub fn new(text: &str) -> Result<Self, toml::de::Error> {
        let _: Table = toml::from_str(text)?;
        Ok(Self {
            text: text.to_owned(),
        })
    }

    pub fn into_string(self) -> String {
        self.text
    }

    /// Remove a direct key or dotted key assignment matching `table.key`.
    pub fn remove_key(&mut self, table: &[&str], key: &str) -> bool {
        let Some(entry) = find_entry(&self.text, table, key) else {
            return false;
        };
        self.text
            .replace_range(entry.line_start..entry.line_end, "");
        true
    }

    /// Set `table.key` to a rendered TOML value, inserting the key at the end
    /// of the table when it is absent.
    pub fn set_key(&mut self, table: &[&str], key: &str, value: &str) -> bool {
        let doc = parse_document(&self.text);
        if let Some(entry) = matching_entry(&doc, table, key) {
            let relative = relative_key(&doc.sections[entry.section].path, table, key);
            let replacement = format!("{relative} = {value}");
            self.text
                .replace_range(entry.key_start..entry.value_end, &replacement);
            return true;
        }

        let Some(section) = doc
            .sections
            .iter()
            .find(|section| section.kind == SectionKind::Table && path_eq(&section.path, table))
        else {
            return false;
        };
        let newline = if self.text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let mut insertion = String::new();
        if section.body_end > 0 && !self.text[..section.body_end].ends_with('\n') {
            insertion.push_str(newline);
        }
        insertion.push_str(key);
        insertion.push_str(" = ");
        insertion.push_str(value);
        insertion.push_str(newline);
        self.text.insert_str(section.body_end, &insertion);
        true
    }

    pub fn set_string_array(&mut self, table: &[&str], key: &str, values: &[String]) -> bool {
        let rendered = string_array_literal(values);
        self.set_key(table, key, &rendered)
    }

    /// Keep only the array entries for which `keep` returns true. Returns the
    /// number of retained entries, or `None` when the key cannot be edited.
    pub fn retain_array(
        &mut self,
        table: &[&str],
        key: &str,
        mut keep: impl FnMut(&Value) -> bool,
    ) -> Option<usize> {
        let entry = find_entry(&self.text, table, key)?;
        let value_start = entry.value_start;
        let value_end = entry.value_end;
        let raw = self.text[value_start..value_end].to_owned();
        let inner = raw.strip_prefix('[')?.strip_suffix(']')?;
        let parsed: Table = toml::from_str(&format!("value = {raw}")).ok()?;
        let values = parsed.get("value")?.as_array()?;

        let segments = split_delimited(inner);
        let mut trailing = None;
        let mut element_count = segments.len();
        if values.is_empty() {
            if !(segments.len() == 1 && is_trivia_only(&inner[segments[0].clone()])) {
                return None;
            }
            element_count = 0;
        } else if segments.len() == values.len() + 1 {
            let last = segments[values.len()].clone();
            if is_trivia_only(&inner[last.clone()]) {
                trailing = Some(last);
                element_count = values.len();
            }
        }
        if element_count != values.len() {
            return None;
        }

        let mut retained = Vec::new();
        let mut kept = 0usize;
        for (segment, value) in segments[..element_count].iter().zip(values) {
            if keep(value) {
                retained.push(&inner[segment.clone()]);
                kept += 1;
            }
        }
        let mut rebuilt = String::from("[");
        rebuilt.push_str(&retained.join(","));
        if !retained.is_empty()
            && let Some(trailing) = trailing
        {
            rebuilt.push(',');
            rebuilt.push_str(&inner[trailing]);
        }
        rebuilt.push(']');
        self.text.replace_range(value_start..value_end, &rebuilt);
        Some(kept)
    }

    /// Remove `key` from the table at `table_path`, whether it is a table
    /// section, a dotted assignment, or an inline table entry.
    pub fn remove_table_entry(&mut self, table_path: &[&str], key: &str) -> bool {
        if self.remove_key(table_path, key) {
            return true;
        }
        let Some((last, parent)) = table_path.split_last() else {
            return false;
        };
        self.remove_inline_table_entry(parent, last, key)
    }

    /// Return the top-level array-of-tables elements paired with their raw
    /// source blocks.
    pub fn array_of_tables(&self, array: &str) -> Option<Vec<ArrayTable>> {
        let semantic: Table = toml::from_str(&self.text).ok()?;
        let items = semantic.get(array)?.as_array()?;
        let doc = parse_document(&self.text);
        let ranges = array_table_ranges(&doc, array, &self.text)?;
        if ranges.len() != items.len() {
            return None;
        }
        let mut tables = Vec::with_capacity(items.len());
        for (item, range) in items.iter().zip(ranges) {
            tables.push(ArrayTable {
                table: item.as_table()?.clone(),
                raw: self.text[range].trim_end().to_owned(),
            });
        }
        Some(tables)
    }

    /// Delete top-level array-of-tables elements for which `keep` returns
    /// false. Returns `None` when `array` is not a top-level array of tables.
    pub fn retain_array_of_tables(
        &mut self,
        array: &str,
        mut keep: impl FnMut(&Table) -> bool,
    ) -> Option<()> {
        let semantic: Table = toml::from_str(&self.text).ok()?;
        let items = semantic.get(array)?.as_array()?;
        let doc = parse_document(&self.text);
        let ranges = array_table_ranges(&doc, array, &self.text)?;
        if ranges.len() != items.len() {
            return None;
        }
        let mut remove = Vec::new();
        for (item, range) in items.iter().zip(ranges) {
            if !keep(item.as_table()?) {
                remove.push(range);
            }
        }
        for range in remove.into_iter().rev() {
            self.text.replace_range(range, "");
        }
        Some(())
    }

    fn remove_inline_table_entry(
        &mut self,
        parent_table: &[&str],
        key: &str,
        entry_key: &str,
    ) -> bool {
        let Some(entry) = find_entry(&self.text, parent_table, key) else {
            return false;
        };
        let value_start = entry.value_start;
        let value_end = entry.value_end;
        let raw = self.text[value_start..value_end].to_owned();
        let Some(inner) = raw.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return false;
        };
        let segments = split_delimited(inner);
        let count = segments.len();
        let trailing_index =
            (count > 1 && is_trivia_only(&inner[segments[count - 1].clone()])).then(|| count - 1);
        let actual_count = trailing_index.unwrap_or(count);
        let mut retained = Vec::new();
        let mut found = false;
        for segment in &segments[..actual_count] {
            let raw_segment = &inner[segment.clone()];
            let matches = unquoted_eq(raw_segment)
                .and_then(|eq| parse_key_path(raw_segment[..eq].trim()))
                .is_some_and(|path| path.as_slice() == [entry_key]);
            if matches {
                found = true;
            } else {
                retained.push(raw_segment);
            }
        }
        if !found {
            return false;
        }
        let mut rebuilt = String::from("{");
        rebuilt.push_str(&retained.join(","));
        if !retained.is_empty()
            && let Some(trailing) = trailing_index
        {
            rebuilt.push(',');
            rebuilt.push_str(&inner[segments[trailing].clone()]);
        }
        rebuilt.push('}');
        self.text.replace_range(value_start..value_end, &rebuilt);
        true
    }
}

fn find_entry(text: &str, table: &[&str], key: &str) -> Option<Entry> {
    let doc = parse_document(text);
    matching_entry(&doc, table, key).cloned()
}

fn matching_entry<'a>(doc: &'a Document, table: &[&str], key: &str) -> Option<&'a Entry> {
    doc.entries.iter().find(|entry| {
        let section = &doc.sections[entry.section];
        section
            .path
            .iter()
            .map(String::as_str)
            .chain(entry.key.iter().map(String::as_str))
            .eq(table.iter().copied().chain(std::iter::once(key)))
    })
}

fn relative_key(section_path: &[String], table: &[&str], key: &str) -> String {
    let suffix = table
        .iter()
        .skip(section_path.len().min(table.len()))
        .copied()
        .chain(std::iter::once(key));
    suffix.collect::<Vec<_>>().join(".")
}

fn path_eq(path: &[String], expected: &[&str]) -> bool {
    path.iter().map(String::as_str).eq(expected.iter().copied())
}

fn string_array_literal(values: &[String]) -> String {
    let mut out = String::from("[");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&quote_string(value));
    }
    out.push(']');
    out
}

fn quote_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn parse_document(text: &str) -> Document {
    let mut sections = vec![Section {
        kind: SectionKind::Table,
        path: Vec::new(),
        start: 0,
        body_start: 0,
        body_end: text.len(),
    }];
    let mut entries = Vec::new();
    let mut current = 0usize;
    let mut pos = 0usize;
    let bytes = text.as_bytes();

    while pos < bytes.len() {
        let line_start = pos;
        let mut i = pos;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'\n' => {
                pos = i + 1;
                continue;
            }
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                pos = i + 2;
                continue;
            }
            b'#' => {
                pos = next_line(text, i);
                continue;
            }
            b'[' => {
                let line_end = find_line_end(text, i);
                let raw_line = &text[i..line_end];
                let header = strip_comment(raw_line).trim_end_matches([' ', '\t', '\r']);
                let (kind, inner) = if let Some(rest) = header.strip_prefix("[[") {
                    (SectionKind::ArrayTable, rest.strip_suffix("]]"))
                } else if let Some(rest) = header.strip_prefix('[') {
                    (SectionKind::Table, rest.strip_suffix(']'))
                } else {
                    (SectionKind::Table, None)
                };
                if let Some(path) = inner.and_then(parse_key_path) {
                    sections[current].body_end = line_start;
                    let body_start = if line_end < bytes.len() {
                        line_end + 1
                    } else {
                        line_end
                    };
                    sections.push(Section {
                        kind,
                        path,
                        start: line_start,
                        body_start,
                        body_end: text.len(),
                    });
                    current = sections.len() - 1;
                    pos = body_start;
                    continue;
                }
                pos = next_line(text, i);
                continue;
            }
            _ => {
                let line_end = find_line_end(text, i);
                if let Some(eq) = unquoted_eq(&text[i..line_end]) {
                    let eq_pos = i + eq;
                    let key_raw = &text[i..eq_pos];
                    let mut value_start = eq_pos + 1;
                    while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
                        value_start += 1;
                    }
                    let (value_end, line_end_pos) = scan_value(text, value_start);
                    if let Some(key) = parse_key_path(key_raw.trim()) {
                        entries.push(Entry {
                            section: current,
                            key,
                            line_start,
                            key_start: i,
                            value_start,
                            value_end,
                            line_end: line_end_pos,
                        });
                    }
                    pos = line_end_pos.max(i + 1);
                    continue;
                }
            }
        }
        pos = next_line(text, i);
    }

    sections[current].body_end = text.len();
    Document { sections, entries }
}

fn array_table_ranges(doc: &Document, array: &str, text: &str) -> Option<Vec<Range<usize>>> {
    let starts: Vec<usize> = doc
        .sections
        .iter()
        .enumerate()
        .filter(|(_, section)| {
            section.kind == SectionKind::ArrayTable
                && section.path.len() == 1
                && section.path[0] == array
        })
        .map(|(index, _)| index)
        .collect();
    if starts.is_empty() {
        return None;
    }
    let mut ranges = Vec::with_capacity(starts.len());
    for (position, &section_index) in starts.iter().enumerate() {
        let next_section_index = starts.get(position + 1).copied();
        let mut end_section = doc.sections.len();
        for (index, section) in doc.sections.iter().enumerate().skip(section_index + 1) {
            if Some(index) == next_section_index {
                end_section = index;
                break;
            }
            if section.path.first().map(String::as_str) != Some(array) {
                end_section = index;
                break;
            }
        }
        let start = doc.sections[section_index].start;
        let mut end = doc.sections[section_index].body_start;
        for section in &doc.sections[section_index + 1..end_section] {
            end = end.max(section.body_start);
        }
        for entry in &doc.entries {
            if entry.section >= section_index && entry.section < end_section {
                end = end.max(entry.line_end);
            }
        }
        ranges.push(start..end.min(text.len()));
    }
    Some(ranges)
}

fn split_delimited(inner: &str) -> Vec<Range<usize>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Normal,
        Basic,
        Literal,
        MultiBasic,
        MultiLiteral,
    }

    let bytes = inner.as_bytes();
    let mut segments = Vec::new();
    let mut segment_start = 0usize;
    let mut depth = 0usize;
    let mut mode = Mode::Normal;
    let mut i = 0usize;

    while i < bytes.len() {
        match mode {
            Mode::Normal => match bytes[i] {
                b'"' => {
                    if bytes[i..].starts_with(b"\"\"\"") {
                        mode = Mode::MultiBasic;
                        i += 3;
                    } else {
                        mode = Mode::Basic;
                        i += 1;
                    }
                }
                b'\'' => {
                    if bytes[i..].starts_with(b"'''") {
                        mode = Mode::MultiLiteral;
                        i += 3;
                    } else {
                        mode = Mode::Literal;
                        i += 1;
                    }
                }
                b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                b'#' => {
                    i = next_line(inner, i);
                }
                b',' if depth == 0 => {
                    segments.push(segment_start..i);
                    segment_start = i + 1;
                    i += 1;
                }
                _ => i += 1,
            },
            Mode::Basic => {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else {
                    if bytes[i] == b'"' {
                        mode = Mode::Normal;
                    }
                    i += 1;
                }
            }
            Mode::Literal => {
                if bytes[i] == b'\'' {
                    mode = Mode::Normal;
                }
                i += 1;
            }
            Mode::MultiBasic => {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i..].starts_with(b"\"\"\"") {
                    mode = Mode::Normal;
                    i += 3;
                } else {
                    i += 1;
                }
            }
            Mode::MultiLiteral => {
                if bytes[i..].starts_with(b"'''") {
                    mode = Mode::Normal;
                    i += 3;
                } else {
                    i += 1;
                }
            }
        }
    }
    segments.push(segment_start..inner.len());
    segments
}

fn is_trivia_only(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'#' => i = next_line(text, i),
            _ => return false,
        }
    }
    true
}

fn unquoted_eq(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
            }
            b'=' => return Some(i),
            b'\n' | b'#' => return None,
            _ => i += 1,
        }
    }
    None
}

fn scan_value(text: &str, start: usize) -> (usize, usize) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Normal,
        Basic,
        Literal,
        MultiBasic,
        MultiLiteral,
    }

    let bytes = text.as_bytes();
    let mut mode = Mode::Normal;
    let mut depth = 0usize;
    let mut i = start;

    while i < bytes.len() {
        match mode {
            Mode::Normal => match bytes[i] {
                b'"' => {
                    if bytes[i..].starts_with(b"\"\"\"") {
                        mode = Mode::MultiBasic;
                        i += 3;
                    } else {
                        mode = Mode::Basic;
                        i += 1;
                    }
                }
                b'\'' => {
                    if bytes[i..].starts_with(b"'''") {
                        mode = Mode::MultiLiteral;
                        i += 3;
                    } else {
                        mode = Mode::Literal;
                        i += 1;
                    }
                }
                b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                b'#' if depth == 0 => {
                    return (trim_value_end(text, start, i), next_line(text, i));
                }
                b'#' => {
                    i = next_line(text, i);
                }
                b'\n' if depth == 0 => {
                    return (trim_value_end(text, start, i), i + 1);
                }
                _ => i += 1,
            },
            Mode::Basic => {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else {
                    if bytes[i] == b'"' {
                        mode = Mode::Normal;
                    }
                    i += 1;
                }
            }
            Mode::Literal => {
                if bytes[i] == b'\'' {
                    mode = Mode::Normal;
                }
                i += 1;
            }
            Mode::MultiBasic => {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                } else if bytes[i..].starts_with(b"\"\"\"") {
                    mode = Mode::Normal;
                    i += 3;
                } else {
                    i += 1;
                }
            }
            Mode::MultiLiteral => {
                if bytes[i..].starts_with(b"'''") {
                    mode = Mode::Normal;
                    i += 3;
                } else {
                    i += 1;
                }
            }
        }
    }
    (trim_value_end(text, start, bytes.len()), bytes.len())
}

fn trim_value_end(text: &str, start: usize, end: usize) -> usize {
    start + text[start..end].trim_end_matches([' ', '\t', '\r']).len()
}

fn parse_key_path(raw: &str) -> Option<Vec<String>> {
    let bytes = raw.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'.' => {
                segments.push(parse_key_segment(&raw[start..i])?);
                i += 1;
                start = i;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
            }
            _ => i += 1,
        }
    }
    segments.push(parse_key_segment(&raw[start..])?);
    Some(segments)
}

fn parse_key_segment(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('"') || raw.starts_with('\'') {
        let table: Table = toml::from_str(&format!("{raw} = 0")).ok()?;
        table.into_iter().next().map(|(key, _)| key)
    } else {
        raw.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            .then(|| raw.to_owned())
    }
}

fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            b'\'' => {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
            }
            b'#' => return &line[..i],
            _ => i += 1,
        }
    }
    line
}

fn find_line_end(text: &str, from: usize) -> usize {
    text[from..]
        .find('\n')
        .map_or(text.len(), |offset| from + offset)
}

fn next_line(text: &str, from: usize) -> usize {
    match text[from..].find('\n') {
        Some(offset) => from + offset + 1,
        None => text.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_config_fixtures_round_trip_unchanged() {
        for fixture in [
            include_str!("../../../turborepo-tests/integration/fixtures/cargo_monorepo/Cargo.toml"),
            include_str!(
                "../../../turborepo-tests/integration/fixtures/uv_monorepo/pyproject.toml"
            ),
            include_str!("../../../turborepo-tests/integration/fixtures/uv_monorepo/uv.lock"),
            include_str!("../../../Cargo.toml"),
        ] {
            let editor = TomlEditor::new(fixture).unwrap();
            assert_eq!(editor.into_string(), fixture);
        }
    }

    #[test]
    fn uv_lock_packages_keep_their_source_blocks_verbatim() {
        let lock =
            include_str!("../../../turborepo-tests/integration/fixtures/uv_monorepo/uv.lock");
        let mut editor = TomlEditor::new(lock).unwrap();
        let packages = editor.array_of_tables("package").unwrap();
        assert_eq!(packages.len(), 2);
        assert!(
            packages[0]
                .raw
                .starts_with("[[package]]\nname = \"py-app\"")
        );
        assert!(packages[0].raw.contains("[package.metadata]"));
        assert_eq!(
            packages[1].raw,
            "[[package]]\nname = \"py-lib\"\nversion = \"0.1.0\"\nsource = { editable = \
             \"python/py-lib\" }"
        );
        editor
            .retain_array_of_tables("package", |table| {
                table.get("name").and_then(Value::as_str) == Some("py-lib")
            })
            .unwrap();
        let pruned = editor.into_string();
        assert!(pruned.starts_with("version = 1\nrevision = 3\nrequires-python = \">=3.9\"\n"));
        assert!(pruned.contains("[manifest]\nmembers = [\n    \"py-app\",\n    \"py-lib\",\n]\n"));
        assert!(pruned.contains(packages[1].raw.as_str()));
        assert!(!pruned.contains("[[package]]\nname = \"py-app\""));
        assert!(!pruned.contains("[package.metadata]"));
    }

    #[test]
    fn edits_preserve_comments_and_untouched_formatting() {
        let source = r#"# Workspace root
[workspace]
resolver = "2"  # pinned resolver
members = ["crates/app", "crates/gone"]  # workspace members
default-members = [
    # retained default
    "crates/app",
    # dropped default
    "crates/gone",
]

# Shared dependencies
[workspace.dependencies]
serde = { version = "1.0.228" }  # used by every crate
path-dep = { path = "crates/gone" }
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.set_string_array(&["workspace"], "members", &["crates/app".to_string()]));
        assert_eq!(
            editor.retain_array(&["workspace"], "default-members", |value| {
                value.as_str() == Some("crates/app")
            }),
            Some(1)
        );
        assert!(editor.remove_table_entry(&["workspace", "dependencies"], "path-dep"));
        assert_eq!(
            editor.into_string(),
            r#"# Workspace root
[workspace]
resolver = "2"  # pinned resolver
members = ["crates/app"]  # workspace members
default-members = [
    # retained default
    "crates/app",
]

# Shared dependencies
[workspace.dependencies]
serde = { version = "1.0.228" }  # used by every crate
"#
        );
    }

    #[test]
    fn inserting_a_key_preserves_existing_section_comments() {
        let mut editor = TomlEditor::new("[tool.uv.workspace]\n# workspace members\n").unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        assert_eq!(
            editor.into_string(),
            "[tool.uv.workspace]\n# workspace members\nmembers = [\"packages/app\"]\n"
        );
    }

    #[test]
    fn invalid_toml_reports_line_and_column_diagnostics() {
        let error = TomlEditor::new("[workspace]\nmembers = []\nmembers = []\n")
            .err()
            .unwrap();
        let diagnostic = error.to_string();
        assert!(
            diagnostic.contains("TOML parse error at line 3, column 1"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("duplicate key"), "{diagnostic}");
        assert!(error.span().is_some());
    }
}
