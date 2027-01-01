//! Compact formatting-preserving TOML edits.
//!
//! The crate validates documents with `toml` and applies edits directly to the
//! original text, so untouched tables, comments, and whitespace stay byte for
//! byte identical.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::{collections::HashSet, ops::Range};

use toml::{Table, Value};

#[cfg(test)]
thread_local! {
    static PARSE_DOCUMENT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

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

struct Edit {
    start: usize,
    end: usize,
    replacement: String,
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
        self.remove_table_entries_iter(table, std::iter::once(key))
    }

    /// Set `table.key` to a rendered TOML value, inserting the key at the end
    /// of the table when it is absent.
    pub fn set_key(&mut self, table: &[&str], key: &str, value: &str) -> bool {
        let Ok(semantic) = toml::from_str::<Table>(&self.text) else {
            return false;
        };
        if !semantic_table_exists(&semantic, table) {
            return false;
        }
        let doc = parse_document(&self.text);
        if let Some(entry) = matching_entry(&doc, table, key) {
            let relative = relative_key(&doc.sections[entry.section].path, table, key);
            let replacement = format!("{relative} = {value}");
            self.text
                .replace_range(entry.key_start..entry.value_end, &replacement);
            return true;
        }

        let target_path: Vec<&str> = table.iter().copied().chain(std::iter::once(key)).collect();
        let inline_ancestor = doc.entries.iter().find_map(|entry| {
            let section_path = &doc.sections[entry.section].path;
            let prefix_len = entry_prefix_len(section_path, &entry.key, &target_path)?;
            self.text[entry.value_start..entry.value_end]
                .starts_with('{')
                .then_some((entry, prefix_len))
        });
        if let Some((entry, prefix_len)) = inline_ancestor {
            let raw = &self.text[entry.value_start..entry.value_end];
            let Some(replacement) =
                set_inline_value_at_path(raw, &target_path[prefix_len..], value)
            else {
                return false;
            };
            self.text
                .replace_range(entry.value_start..entry.value_end, &replacement);
            return true;
        }

        let Some(section) = doc
            .sections
            .iter()
            .filter(|section| {
                section.kind == SectionKind::Table
                    && section.path.len() <= table.len()
                    && path_eq(&section.path, &table[..section.path.len()])
            })
            .max_by_key(|section| section.path.len())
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
        let relative = relative_key(&section.path, table, key);
        insertion.push_str(&relative);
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
    /// section, a dotted assignment, a child table section, or an inline
    /// table entry.
    pub fn remove_table_entry(&mut self, table_path: &[&str], key: &str) -> bool {
        self.remove_table_entries_iter(table_path, std::iter::once(key))
    }

    /// Remove every key in `keys` from the table at `table_path` in a single
    /// pass over the document. Handles direct and dotted assignments, child
    /// table sections, and entries inside an inline table.
    pub fn remove_table_entries(&mut self, table_path: &[&str], keys: &[String]) -> bool {
        self.remove_table_entries_iter(table_path, keys.iter().map(String::as_str))
    }

    fn remove_table_entries_iter<'a>(
        &mut self,
        table_path: &[&str],
        keys: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        let removed_keys: HashSet<&str> = keys.into_iter().collect();
        if removed_keys.is_empty() {
            return false;
        }
        let doc = parse_document(&self.text);
        let mut section_ends: Vec<usize> = doc
            .sections
            .iter()
            .map(|section| section.body_start)
            .collect();
        for entry in &doc.entries {
            let end = &mut section_ends[entry.section];
            *end = (*end).max(entry.line_end);
        }

        let mut edits = Vec::new();
        for (index, section) in doc.sections.iter().enumerate() {
            if section_path_matches_removed(&section.path, table_path, &removed_keys) {
                edits.push(Edit {
                    start: section.start,
                    end: section_ends[index],
                    replacement: String::new(),
                });
            }
        }
        for entry in &doc.entries {
            let section_path = &doc.sections[entry.section].path;
            if path_matches_removed(section_path, &entry.key, table_path, &removed_keys) {
                edits.push(Edit {
                    start: entry.line_start,
                    end: entry.line_end,
                    replacement: String::new(),
                });
            } else if let Some(prefix_len) = entry_prefix_len(section_path, &entry.key, table_path)
                && self.text[entry.value_start..entry.value_end].starts_with('{')
                && let Some(replacement) = remove_inline_table_entries_at_path(
                    &self.text[entry.value_start..entry.value_end],
                    &table_path[prefix_len..],
                    &removed_keys,
                )
            {
                edits.push(Edit {
                    start: entry.value_start,
                    end: entry.value_end,
                    replacement,
                });
            }
        }
        self.apply_edits(edits)
    }

    fn apply_edits(&mut self, mut edits: Vec<Edit>) -> bool {
        edits.retain(|edit| edit.start < edit.end);
        if edits.is_empty() {
            return false;
        }
        edits.sort_by_key(|edit| (edit.start, edit.end));
        let mut output = String::with_capacity(self.text.len());
        let mut cursor = 0usize;
        for edit in edits {
            if edit.start < cursor {
                continue;
            }
            output.push_str(&self.text[cursor..edit.start]);
            output.push_str(&edit.replacement);
            cursor = edit.end;
        }
        output.push_str(&self.text[cursor..]);
        self.text = output;
        true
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
        let edits = items
            .iter()
            .zip(ranges)
            .filter_map(|(item, range)| {
                (!keep(item.as_table()?)).then_some(Edit {
                    start: range.start,
                    end: range.end,
                    replacement: String::new(),
                })
            })
            .collect();
        self.apply_edits(edits);
        Some(())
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

fn entry_prefix_len(section_path: &[String], entry_key: &[String], path: &[&str]) -> Option<usize> {
    let len = section_path.len() + entry_key.len();
    if len > path.len() {
        return None;
    }
    section_path
        .iter()
        .map(String::as_str)
        .chain(entry_key.iter().map(String::as_str))
        .eq(path[..len].iter().copied())
        .then_some(len)
}

fn semantic_table_exists(root: &Table, table: &[&str]) -> bool {
    let Some((last, prefix)) = table.split_last() else {
        return true;
    };
    let mut current = root;
    for segment in prefix {
        let Some(next) = current.get(*segment).and_then(Value::as_table) else {
            return false;
        };
        current = next;
    }
    current.get(*last).is_some_and(Value::is_table)
}

fn path_matches_removed(
    section_path: &[String],
    entry_key: &[String],
    table_path: &[&str],
    removed_keys: &HashSet<&str>,
) -> bool {
    let mut matched_key = false;
    for (index, segment) in section_path
        .iter()
        .chain(entry_key.iter())
        .map(String::as_str)
        .enumerate()
    {
        if index < table_path.len() {
            if segment != table_path[index] {
                return false;
            }
        } else if index == table_path.len() {
            if !removed_keys.contains(segment) {
                return false;
            }
            matched_key = true;
        } else {
            return matched_key;
        }
    }
    matched_key
}

fn section_path_matches_removed(
    section_path: &[String],
    table_path: &[&str],
    removed_keys: &HashSet<&str>,
) -> bool {
    section_path.len() > table_path.len()
        && section_path
            .iter()
            .take(table_path.len())
            .map(String::as_str)
            .eq(table_path.iter().copied())
        && removed_keys.contains(section_path[table_path.len()].as_str())
}

fn remove_inline_table_entries_at_path(
    raw: &str,
    path: &[&str],
    removed_keys: &HashSet<&str>,
) -> Option<String> {
    let inner = raw.strip_prefix('{')?.strip_suffix('}')?;
    let segments = split_delimited(inner);
    let count = segments.len();
    let trailing_index =
        (count > 1 && is_trivia_only(&inner[segments[count - 1].clone()])).then(|| count - 1);
    let actual_count = trailing_index.unwrap_or(count);
    let empty =
        actual_count == 0 || (actual_count == 1 && is_trivia_only(&inner[segments[0].clone()]));
    if empty {
        return None;
    }

    let mut retained = Vec::with_capacity(actual_count);
    let mut removed = false;
    let mut last_removed = false;
    for (index, segment) in segments[..actual_count].iter().enumerate() {
        let raw_segment = &inner[segment.clone()];
        let Some((eq, key_path)) = inline_segment_key(raw_segment) else {
            retained.push(raw_segment.to_owned());
            continue;
        };
        if key_path.len() > path.len()
            && key_path[..path.len()]
                .iter()
                .map(String::as_str)
                .eq(path.iter().copied())
            && removed_keys.contains(key_path[path.len()].as_str())
        {
            removed = true;
            last_removed = index + 1 == actual_count;
            continue;
        }
        let range = inline_segment_value_range(raw_segment, eq);
        let key_matches = key_path.len() <= path.len()
            && key_path
                .iter()
                .map(String::as_str)
                .eq(path[..key_path.len()].iter().copied());
        if key_matches {
            let raw_value = &raw_segment[range.clone()];
            if let Some(updated) = remove_inline_table_entries_at_path(
                raw_value,
                &path[key_path.len()..],
                removed_keys,
            ) {
                retained.push(replace_inline_segment_value(raw_segment, &range, &updated));
                removed = true;
                continue;
            }
        }
        retained.push(raw_segment.to_owned());
    }
    if !removed {
        return None;
    }
    let mut rebuilt = String::from("{");
    rebuilt.push_str(&retained.join(","));
    if !retained.is_empty() {
        if let Some(trailing) = trailing_index {
            rebuilt.push(',');
            rebuilt.push_str(&inner[segments[trailing].clone()]);
        } else if last_removed {
            let trimmed = inner.trim_end_matches([' ', '\t', '\r', '\n']);
            rebuilt.push_str(&inner[trimmed.len()..]);
        }
    }
    rebuilt.push('}');
    Some(rebuilt)
}

fn set_inline_value_at_path(raw: &str, path: &[&str], value: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let inner = raw.strip_prefix('{')?.strip_suffix('}')?;
    let segments = split_delimited(inner);
    let count = segments.len();
    let trailing_index =
        (count > 1 && is_trivia_only(&inner[segments[count - 1].clone()])).then(|| count - 1);
    let actual_count = trailing_index.unwrap_or(count);
    let empty =
        actual_count == 0 || (actual_count == 1 && is_trivia_only(&inner[segments[0].clone()]));
    let key_source = path.join(".");

    if empty {
        let mut rebuilt = String::from("{");
        if inner.is_empty() {
            rebuilt.push_str(&key_source);
            rebuilt.push_str(" = ");
            rebuilt.push_str(value);
        } else {
            rebuilt.push(' ');
            rebuilt.push_str(&key_source);
            rebuilt.push_str(" = ");
            rebuilt.push_str(value);
            rebuilt.push(' ');
        }
        rebuilt.push('}');
        return Some(rebuilt);
    }

    let mut parts = Vec::with_capacity(actual_count + 1);
    let mut found = false;
    for segment in &segments[..actual_count] {
        let raw_segment = &inner[segment.clone()];
        let Some((eq, key_path)) = inline_segment_key(raw_segment) else {
            parts.push(raw_segment.to_owned());
            continue;
        };
        let key_matches = key_path.len() <= path.len()
            && key_path
                .iter()
                .map(String::as_str)
                .eq(path[..key_path.len()].iter().copied());
        let range = inline_segment_value_range(raw_segment, eq);
        if key_matches && key_path.len() == path.len() {
            parts.push(replace_inline_segment_value(raw_segment, &range, value));
            found = true;
        } else if key_matches {
            let raw_value = &raw_segment[range.clone()];
            if let Some(updated) =
                set_inline_value_at_path(raw_value, &path[key_path.len()..], value)
            {
                parts.push(replace_inline_segment_value(raw_segment, &range, &updated));
                found = true;
            } else {
                parts.push(raw_segment.to_owned());
            }
        } else {
            parts.push(raw_segment.to_owned());
        }
    }

    let trailing = trailing_index.map(|index| &inner[segments[index].clone()]);
    let mut rebuilt = String::from("{");
    if found {
        rebuilt.push_str(&parts.join(","));
        if let Some(trailing) = trailing {
            rebuilt.push(',');
            rebuilt.push_str(trailing);
        }
    } else {
        let last = parts.last_mut()?;
        let trimmed_len = last.trim_end_matches([' ', '\t', '\r', '\n']).len();
        let tail_ws = last[trimmed_len..].to_owned();
        last.truncate(trimmed_len);
        if let Some(comment_index) = inline_trailing_comment_index(last) {
            let prefix = &last[..comment_index];
            let prefix_trimmed = prefix.trim_end_matches([' ', '\t', '\r', '\n']);
            let gap = &prefix[prefix_trimmed.len()..];
            let comment = &last[comment_index..];
            let leading_len = last.len() - last.trim_start_matches([' ', '\t', '\r', '\n']).len();
            let leading = &last[..leading_len];
            let indent = if leading.contains('\n') {
                leading.rsplit('\n').next().unwrap_or("")
            } else {
                ""
            };
            let newline = if last.contains("\r\n") || tail_ws.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let updated =
                format!("{prefix_trimmed},{gap}{comment}{newline}{indent}{key_source} = {value}");
            *last = updated;
        } else {
            parts.push(format!(" {key_source} = {value}"));
        }
        rebuilt.push_str(&parts.join(","));
        rebuilt.push_str(&tail_ws);
        if let Some(trailing) = trailing {
            rebuilt.push(',');
            rebuilt.push_str(trailing);
        }
    }
    rebuilt.push('}');
    Some(rebuilt)
}

fn inline_segment_key(raw: &str) -> Option<(usize, Vec<String>)> {
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    loop {
        while start < bytes.len() && matches!(bytes[start], b' ' | b'\t' | b'\r' | b'\n') {
            start += 1;
        }
        if start < bytes.len() && bytes[start] == b'#' {
            start = next_line(raw, start);
            continue;
        }
        break;
    }
    let eq = start + unquoted_eq(&raw[start..])?;
    let key_path = parse_key_path(raw[start..eq].trim())?;
    Some((eq, key_path))
}

fn inline_segment_value_range(raw: &str, eq: usize) -> Range<usize> {
    let bytes = raw.as_bytes();
    let mut start = eq + 1;
    loop {
        while start < bytes.len() && matches!(bytes[start], b' ' | b'\t' | b'\r' | b'\n') {
            start += 1;
        }
        if start < bytes.len() && bytes[start] == b'#' {
            start = next_line(raw, start);
            continue;
        }
        break;
    }
    let stop = inline_value_end(raw, start);
    let end = start
        + raw[start..stop]
            .trim_end_matches([' ', '\t', '\r', '\n'])
            .len();
    start..end
}

fn inline_value_end(raw: &str, start: usize) -> usize {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Normal,
        Basic,
        Literal,
        MultiBasic,
        MultiLiteral,
    }

    let bytes = raw.as_bytes();
    let mut mode = Mode::Normal;
    let mut depth = 0usize;
    let mut i = start;
    let mut stop = bytes.len();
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
                    stop = i;
                    break;
                }
                b'#' => {
                    i = next_line(raw, i);
                }
                b'\n' if depth == 0 => {
                    stop = i;
                    break;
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
                    while i < bytes.len() && bytes[i] == b'"' {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            Mode::MultiLiteral => {
                if bytes[i..].starts_with(b"'''") {
                    mode = Mode::Normal;
                    while i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
        }
    }
    stop
}

fn inline_trailing_comment_index(segment: &str) -> Option<usize> {
    let (eq, _) = inline_segment_key(segment)?;
    let range = inline_segment_value_range(segment, eq);
    segment[range.end..]
        .find('#')
        .map(|offset| range.end + offset)
}

fn replace_inline_segment_value(raw: &str, range: &Range<usize>, value: &str) -> String {
    let mut out = String::with_capacity(raw.len() + value.len());
    out.push_str(&raw[..range.start]);
    out.push_str(value);
    out.push_str(&raw[range.end..]);
    out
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
    #[cfg(test)]
    PARSE_DOCUMENT_CALLS.with(|calls| calls.set(calls.get() + 1));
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
    let mut entry_cursor = 0usize;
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
        while entry_cursor < doc.entries.len() && doc.entries[entry_cursor].section < section_index
        {
            entry_cursor += 1;
        }
        while entry_cursor < doc.entries.len() && doc.entries[entry_cursor].section < end_section {
            end = end.max(doc.entries[entry_cursor].line_end);
            entry_cursor += 1;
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
                    while i < bytes.len() && bytes[i] == b'"' {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            Mode::MultiLiteral => {
                if bytes[i..].starts_with(b"'''") {
                    mode = Mode::Normal;
                    while i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                    }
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
                    while i < bytes.len() && bytes[i] == b'"' {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            Mode::MultiLiteral => {
                if bytes[i..].starts_with(b"'''") {
                    mode = Mode::Normal;
                    while i < bytes.len() && bytes[i] == b'\'' {
                        i += 1;
                    }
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
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence, TestRunner},
    };

    use super::*;

    fn proptest_config(cases: u32) -> ProptestConfig {
        ProptestConfig {
            cases,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

    fn line_ending_strategy() -> impl Strategy<Value = &'static str> {
        prop_oneof![Just("\n"), Just("\r\n")]
    }

    fn toml_comment_strategy() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            Just("# ascii comment"),
            Just("# café 日本語 🚀 𝄞"),
            Just("# escaped \"quotes\" and \\backslashes\\"),
        ]
    }

    fn toml_basic_string_piece() -> impl Strategy<Value = (&'static str, &'static str)> {
        prop_oneof![
            Just(("pkg", "pkg")),
            Just(("crates/app", "crates/app")),
            Just(("café", "café")),
            Just(("日本語", "日本語")),
            Just(("€", "€")),
            Just(("🚀", "🚀")),
            Just(("𝄞", "𝄞")),
            Just((r#"\""#, "\"")),
            Just((r"\\", "\\")),
            Just((r"\n", "\n")),
            Just((r"\r\n", "\r\n")),
            Just((r"\t", "\t")),
            Just((r"\u00e9", "é")),
            Just((r"\U0001F680", "🚀")),
        ]
    }

    fn toml_basic_string_pair() -> impl Strategy<Value = (String, String)> {
        prop::collection::vec(toml_basic_string_piece(), 1..5).prop_map(|pieces| {
            let mut raw = String::new();
            let mut decoded = String::new();
            for (r, d) in pieces {
                raw.push_str(r);
                decoded.push_str(d);
            }
            (raw, decoded)
        })
    }

    #[derive(Debug, Clone)]
    enum TomlDiagnosticCase {
        DuplicateBareKey,
        DuplicateQuotedUtf8Key,
        InvalidBasicEscape,
        UnquotedValueToken,
        DuplicateTableHeader,
    }

    fn toml_diagnostic_case() -> impl Strategy<Value = TomlDiagnosticCase> {
        prop_oneof![
            Just(TomlDiagnosticCase::DuplicateBareKey),
            Just(TomlDiagnosticCase::DuplicateQuotedUtf8Key),
            Just(TomlDiagnosticCase::InvalidBasicEscape),
            Just(TomlDiagnosticCase::UnquotedValueToken),
            Just(TomlDiagnosticCase::DuplicateTableHeader),
        ]
    }

    fn assert_toml_diagnostic_slices_offending_token(
        nl: &str,
        comment: &str,
        prefix_raw: &str,
        case: &TomlDiagnosticCase,
    ) -> Result<(), TestCaseError> {
        let mut source = String::new();
        source.push_str(comment);
        source.push_str(nl);
        source.push_str("[workspace]");
        source.push_str(nl);
        source.push_str("note = \"");
        source.push_str(prefix_raw);
        source.push('"');
        source.push_str(nl);
        source.push_str("literal = 'café\\日本語🚀'");
        source.push_str(nl);

        let (expected_start, expected_end, expected_token) = match case {
            TomlDiagnosticCase::DuplicateBareKey => {
                source.push_str("members = []");
                source.push_str(nl);
                let start = source.len();
                source.push_str("members");
                let end = source.len();
                source.push_str(" = []");
                source.push_str(nl);
                (start, end, "members")
            }
            TomlDiagnosticCase::DuplicateQuotedUtf8Key => {
                let key_token = "\"日本語\\n🚀\"";
                source.push_str(key_token);
                source.push_str(" = 1");
                source.push_str(nl);
                let start = source.len();
                source.push_str(key_token);
                let end = source.len();
                source.push_str(" = 2");
                source.push_str(nl);
                (start, end, key_token)
            }
            TomlDiagnosticCase::InvalidBasicEscape => {
                source.push_str("bad = \"café");
                let start = source.len();
                source.push_str("\\q");
                let end = source.len();
                source.push_str("🚀\"");
                source.push_str(nl);
                (start, end, "\\q")
            }
            TomlDiagnosticCase::UnquotedValueToken => {
                source.push_str("bad = ");
                let start = source.len();
                source.push_str("nope");
                let end = source.len();
                source.push_str(nl);
                (start, end, "nope")
            }
            TomlDiagnosticCase::DuplicateTableHeader => {
                source.push_str(nl);
                source.push('[');
                let start = source.len();
                source.push_str("workspace");
                let end = source.len();
                source.push(']');
                source.push_str(nl);
                (start, end, "workspace")
            }
        };

        let error = TomlEditor::new(&source)
            .err()
            .expect("invalid TOML must return parse error");
        let message = error.to_string();
        prop_assert!(!message.is_empty());

        let span = error
            .span()
            .expect("TOML parse error must expose byte span in original source");
        prop_assert!(span.start <= span.end && span.end <= source.len());
        prop_assert!(source.is_char_boundary(span.start));
        prop_assert!(source.is_char_boundary(span.end));

        let sliced = &source[span.clone()];
        match case {
            TomlDiagnosticCase::InvalidBasicEscape => {
                // `toml` points either at the invalid escape character `q` or
                // at the `\q` sequence inside the string literal.
                prop_assert!(
                    span.start >= expected_start && span.end <= expected_end,
                    "expected invalid escape span within {expected_start}..{expected_end} \
                     ({expected_token:?}), got {span:?} ({sliced:?})"
                );
            }
            TomlDiagnosticCase::UnquotedValueToken => {
                // `toml` points at the first byte of the unexpected bare value
                // or the whole token.
                prop_assert!(
                    span.start >= expected_start && span.end <= expected_end,
                    "expected bad value span within {expected_start}..{expected_end} \
                     ({expected_token:?}), got {span:?} ({sliced:?})"
                );
            }
            TomlDiagnosticCase::DuplicateBareKey
            | TomlDiagnosticCase::DuplicateQuotedUtf8Key
            | TomlDiagnosticCase::DuplicateTableHeader => {
                prop_assert_eq!(span, expected_start..expected_end);
                prop_assert_eq!(sliced, expected_token);
            }
        }
        Ok(())
    }

    fn assert_toml_editor_preserves_spans_and_decodes(
        nl: &str,
        comment: &str,
        (kept_raw, kept_decoded): &(String, String),
        (dropped_raw, dropped_decoded): &(String, String),
        (updated_raw, updated_decoded): &(String, String),
    ) -> Result<(), TestCaseError> {
        let mut source = String::new();
        source.push_str(comment);
        source.push_str(nl);
        source.push_str("[workspace]");
        source.push_str(nl);
        source.push_str("note = \"");
        source.push_str(kept_raw);
        source.push_str("\"  ");
        source.push_str(comment);
        source.push_str(nl);
        source.push_str("members = [\"");
        source.push_str(kept_raw);
        source.push_str("\", \"");
        source.push_str(dropped_raw);
        source.push_str("\"]");
        source.push_str(nl);
        source.push_str("default-members = [");
        source.push_str(nl);
        source.push_str("  \"keep:");
        source.push_str(kept_raw);
        source.push_str("\",  ");
        source.push_str(comment);
        source.push_str(nl);
        source.push_str("  \"drop:");
        source.push_str(dropped_raw);
        source.push_str("\",");
        source.push_str(nl);
        source.push(']');
        source.push_str(nl);
        source.push_str(nl);
        source.push_str("[workspace.dependencies]");
        source.push_str(nl);
        source.push_str("kept = { path = \"");
        source.push_str(kept_raw);
        source.push_str("\" }");
        source.push_str(nl);
        source.push_str("\"日本語\\n🚀\" = { path = \"");
        source.push_str(dropped_raw);
        source.push_str("\" }");
        source.push_str(nl);
        source.push_str(nl);
        source.push_str("[tool.uv]");
        source.push_str(nl);
        source.push_str("sources = { \"日本語\\n🚀\" = { workspace = true }, kept = { path = \"");
        source.push_str(kept_raw);
        source.push_str("\" } }");
        source.push_str(nl);
        source.push_str(nl);

        let pkg0_start = source.len();
        source.push_str("[[package]]");
        source.push_str(nl);
        source.push_str("name = \"keep-pkg\"");
        source.push_str(nl);
        source.push_str("label = \"");
        source.push_str(kept_raw);
        source.push('"');
        source.push_str(nl);
        source.push_str("[package.metadata]");
        source.push_str(nl);
        source.push_str("raw = '''café '日本語' 🚀'''");
        source.push_str(nl);
        let pkg0_expected = source[pkg0_start..].trim_end().to_owned();
        source.push_str(nl);

        let pkg1_start = source.len();
        source.push_str("[[package]]");
        source.push_str(nl);
        source.push_str("name = \"drop-pkg\"");
        source.push_str(nl);
        source.push_str("label = \"");
        source.push_str(dropped_raw);
        source.push('"');
        source.push_str(nl);
        let pkg1_expected = source[pkg1_start..].trim_end().to_owned();

        let mut editor = TomlEditor::new(&source).expect("generated TOML must parse");
        let packages = editor
            .array_of_tables("package")
            .expect("package array-of-tables must be found");
        prop_assert_eq!(packages.len(), 2);
        prop_assert_eq!(&packages[0].raw, &pkg0_expected);
        prop_assert_eq!(&packages[1].raw, &pkg1_expected);
        prop_assert_eq!(
            packages[0].table.get("label").and_then(Value::as_str),
            Some(kept_decoded.as_str())
        );
        prop_assert_eq!(
            packages[1].table.get("label").and_then(Value::as_str),
            Some(dropped_decoded.as_str())
        );

        prop_assert!(editor.set_string_array(
            &["workspace"],
            "members",
            std::slice::from_ref(updated_decoded),
        ));
        let expected_kept_default = format!("keep:{kept_decoded}");
        prop_assert_eq!(
            editor.retain_array(&["workspace"], "default-members", |value| {
                value.as_str() == Some(expected_kept_default.as_str())
            }),
            Some(1)
        );
        let utf8_key = vec!["日本語\n🚀".to_owned()];
        prop_assert!(editor.remove_table_entries(&["workspace", "dependencies"], &utf8_key));
        prop_assert!(editor.remove_table_entries(&["tool", "uv", "sources"], &utf8_key));
        editor
            .retain_array_of_tables("package", |table| {
                table.get("name").and_then(Value::as_str) == Some("keep-pkg")
            })
            .expect("retain_array_of_tables must succeed");

        let edited = editor.into_string();
        let expected_header = format!("{comment}{nl}[workspace]{nl}");
        prop_assert!(edited.starts_with(&expected_header));
        prop_assert!(edited.contains(&pkg0_expected));
        prop_assert!(!edited.contains("drop-pkg"));
        prop_assert!(!edited.contains("\"日本語\\n🚀\""));

        let parsed: Table = toml::from_str(&edited).expect("edited TOML must remain valid");
        prop_assert_eq!(
            parsed["workspace"]["note"].as_str(),
            Some(kept_decoded.as_str())
        );
        prop_assert_eq!(
            parsed["workspace"]["members"][0].as_str(),
            Some(updated_decoded.as_str())
        );
        prop_assert_eq!(
            parsed["workspace"]["default-members"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        prop_assert_eq!(
            parsed["workspace"]["default-members"][0].as_str(),
            Some(expected_kept_default.as_str())
        );
        let deps = parsed["workspace"]["dependencies"].as_table().unwrap();
        prop_assert_eq!(deps.keys().collect::<Vec<_>>(), vec!["kept"]);
        prop_assert_eq!(deps["kept"]["path"].as_str(), Some(kept_decoded.as_str()));
        let sources = parsed["tool"]["uv"]["sources"].as_table().unwrap();
        prop_assert_eq!(sources.keys().collect::<Vec<_>>(), vec!["kept"]);
        prop_assert_eq!(
            sources["kept"]["path"].as_str(),
            Some(kept_decoded.as_str())
        );
        let oracle: Table =
            toml::from_str(&format!("v = \"{updated_raw}\"")).expect("oracle string must parse");
        prop_assert_eq!(oracle["v"].as_str(), Some(updated_decoded.as_str()));

        let remaining = parsed["package"].as_array().unwrap();
        prop_assert_eq!(remaining.len(), 1);
        prop_assert_eq!(remaining[0]["name"].as_str(), Some("keep-pkg"));
        prop_assert_eq!(remaining[0]["label"].as_str(), Some(kept_decoded.as_str()));
        Ok(())
    }

    proptest! {
        #![proptest_config(proptest_config(48))]

        #[test]
        fn proptest_toml_parse_error_spans_slice_offending_tokens(
            nl in line_ending_strategy(),
            comment in toml_comment_strategy(),
            (prefix_raw, _) in toml_basic_string_pair(),
            case in toml_diagnostic_case(),
        ) {
            assert_toml_diagnostic_slices_offending_token(nl, comment, &prefix_raw, &case)?;
        }

        #[test]
        fn proptest_toml_editor_preserves_utf8_escapes_and_crlf_spans(
            nl in line_ending_strategy(),
            comment in toml_comment_strategy(),
            kept in toml_basic_string_pair(),
            dropped in toml_basic_string_pair(),
            updated in toml_basic_string_pair(),
        ) {
            assert_toml_editor_preserves_spans_and_decodes(
                nl,
                comment,
                &kept,
                &dropped,
                &updated,
            )?;
        }
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn extended_toml_span_exploration() {
        let mut diag_runner = TestRunner::new(proptest_config(256));
        diag_runner
            .run(
                &(
                    line_ending_strategy(),
                    toml_comment_strategy(),
                    toml_basic_string_pair(),
                    toml_diagnostic_case(),
                ),
                |(nl, comment, (prefix_raw, _), case)| {
                    assert_toml_diagnostic_slices_offending_token(nl, comment, &prefix_raw, &case)
                },
            )
            .unwrap();

        let mut edit_runner = TestRunner::new(proptest_config(256));
        edit_runner
            .run(
                &(
                    line_ending_strategy(),
                    toml_comment_strategy(),
                    toml_basic_string_pair(),
                    toml_basic_string_pair(),
                    toml_basic_string_pair(),
                ),
                |(nl, comment, kept, dropped, updated)| {
                    assert_toml_editor_preserves_spans_and_decodes(
                        nl, comment, &kept, &dropped, &updated,
                    )
                },
            )
            .unwrap();
    }

    #[test]
    fn unterminated_toml_string_reports_valid_utf8_span() {
        for source in [
            "# 日本語 🚀\r\n[workspace]\r\nname = \"café\\n🚀\r\n",
            "[workspace]\nname = '日本語🚀\n",
            "[workspace]\r\nname = \"\"\"日本語\\n🚀\r\n",
        ] {
            let error = TomlEditor::new(source)
                .err()
                .expect("unterminated TOML string must fail");
            assert!(!error.to_string().is_empty());
            if let Some(span) = error.span() {
                assert!(span.start <= span.end && span.end <= source.len());
                assert!(source.is_char_boundary(span.start));
                assert!(source.is_char_boundary(span.end));
            }
        }
    }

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
    fn bulk_table_removal_handles_all_spellings_in_one_parse() {
        let source = r#"[workspace]
members = ["crates/app", "crates/gone"]

[workspace.dependencies]
kept = { version = "1" }
direct-gone = { path = "crates/direct" }
dotted-gone.path = "crates/dotted"

[workspace.dependencies.gone]
path = "crates/gone"

[workspace.dependencies.gone.sub]
path = "crates/gone/sub"

[tool.uv]
sources = { gone = { workspace = true }, other = { workspace = true }, kept = { workspace = true } }
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        let removed: Vec<String> = ["direct-gone", "dotted-gone", "gone"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        PARSE_DOCUMENT_CALLS.with(|calls| calls.set(0));
        assert!(editor.remove_table_entries(&["workspace", "dependencies"], &removed));
        assert_eq!(PARSE_DOCUMENT_CALLS.with(|calls| calls.get()), 1);
        let removed: Vec<String> = ["gone", "other"].into_iter().map(str::to_owned).collect();
        assert!(editor.remove_table_entries(&["tool", "uv", "sources"], &removed));

        let pruned = editor.into_string();
        assert!(!pruned.contains("direct-gone"));
        assert!(!pruned.contains("dotted-gone"));
        assert!(!pruned.contains("[workspace.dependencies.gone]"));
        assert!(!pruned.contains("[workspace.dependencies.gone.sub]"));
        let parsed: Table = pruned.parse().unwrap();
        let dependencies = parsed["workspace"]["dependencies"].as_table().unwrap();
        assert_eq!(dependencies.keys().collect::<Vec<_>>(), vec!["kept"]);
        let sources = parsed["tool"]["uv"]["sources"].as_table().unwrap();
        assert_eq!(sources.keys().collect::<Vec<_>>(), vec!["kept"]);
        assert_eq!(sources["kept"]["workspace"].as_bool(), Some(true));
    }

    #[test]
    fn updates_inline_and_implicit_tables() {
        let mut editor = TomlEditor::new(
            "[tool.uv]\nworkspace = { members = [\"packages/app\", \"packages/gone\"] }\n",
        )
        .unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        assert_eq!(
            editor.into_string(),
            "[tool.uv]\nworkspace = { members = [\"packages/app\"] }\n"
        );

        let mut editor =
            TomlEditor::new("[workspace]\npackage = { version = \"0.1.0\" }\n").unwrap();
        assert!(editor.set_key(&["workspace", "package"], "edition", "\"2021\""));
        assert_eq!(
            editor.into_string(),
            "[workspace]\npackage = { version = \"0.1.0\", edition = \"2021\" }\n"
        );

        let mut editor = TomlEditor::new("[workspace.package]\nversion = \"0.1.0\"\n").unwrap();
        assert!(editor.set_string_array(&["workspace"], "members", &["crates/app".to_string()]));
        let implicit_section = editor.into_string();
        assert!(
            implicit_section
                .starts_with("workspace.members = [\"crates/app\"]\n[workspace.package]\n")
        );
        let parsed: Table = implicit_section.parse().unwrap();
        assert_eq!(
            parsed["workspace"]["package"]["version"].as_str(),
            Some("0.1.0")
        );

        let mut editor = TomlEditor::new("[tool.uv]\nworkspace.other = 1\n").unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        let implicit_dotted = editor.into_string();
        assert!(implicit_dotted.contains("workspace.members = [\"packages/app\"]"));
        let parsed: Table = implicit_dotted.parse().unwrap();
        assert_eq!(
            parsed["tool"]["uv"]["workspace"]["members"][0].as_str(),
            Some("packages/app")
        );

        let mut missing = TomlEditor::new("[project]\nname = \"x\"\n").unwrap();
        assert!(!missing.set_key(&["workspace"], "members", "[]"));
    }

    #[test]
    fn edits_nested_inline_ancestor_tables() {
        let source = "[tool]\nuv = { workspace = { members = [\"packages/app\", \
                      \"packages/gone\"], exclude = [\"packages/skipped\"] } }\n";
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        assert_eq!(
            editor.into_string(),
            "[tool]\nuv = { workspace = { members = [\"packages/app\"], exclude = \
             [\"packages/skipped\"] } }\n"
        );

        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.remove_key(&["tool", "uv", "workspace"], "exclude"));
        assert_eq!(
            editor.into_string(),
            "[tool]\nuv = { workspace = { members = [\"packages/app\", \"packages/gone\"] } }\n"
        );
    }

    #[test]
    fn removes_entries_nested_in_inline_ancestors() {
        let source = r#"workspace = { members = ["crates/app", "crates/gone"], dependencies = { kept = { path = "crates/app" }, gone = { path = "crates/gone" } } }
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.remove_table_entries(&["workspace", "dependencies"], &["gone".to_string()]));
        let edited = editor.into_string();
        assert_eq!(
            edited,
            r#"workspace = { members = ["crates/app", "crates/gone"], dependencies = { kept = { path = "crates/app" } } }
"#
        );
        let parsed: Table = edited.parse().unwrap();
        assert_eq!(
            parsed["workspace"]["dependencies"]
                .as_table()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn edits_multiline_inline_tables_with_leading_trivia() {
        let source = r#"[tool]
uv = {
  workspace = {
    members = ["packages/app", "packages/gone"],
    exclude = ["packages/skipped"],
  },
  sources = {
    gone = { workspace = true },
    py-app = { workspace = true },
  },
}
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        assert!(editor.remove_key(&["tool", "uv", "workspace"], "exclude"));
        assert!(editor.remove_table_entries(&["tool", "uv", "sources"], &["gone".to_string()]));
        assert_eq!(
            editor.into_string(),
            r#"[tool]
uv = {
  workspace = {
    members = ["packages/app"],
  },
  sources = {
    py-app = { workspace = true },
  },
}
"#
        );
    }

    #[test]
    fn removes_dependencies_from_multiline_inline_table() {
        let source = r#"workspace = {
  members = ["crates/app", "crates/gone"],
  dependencies = {
    kept = { path = "crates/app" },
    gone = { path = "crates/gone" },
  },
}
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.remove_table_entries(&["workspace", "dependencies"], &["gone".to_string()]));
        assert_eq!(
            editor.into_string(),
            r#"workspace = {
  members = ["crates/app", "crates/gone"],
  dependencies = {
    kept = { path = "crates/app" },
  },
}
"#
        );
    }

    #[test]
    fn excludes_trailing_comments_from_inline_value_spans() {
        let source = "[tool]\nuv = {\n  workspace = { members = [\"packages/app\", \
                      \"packages/gone\"] } # ws\n}\n";
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        assert_eq!(
            editor.into_string(),
            "[tool]\nuv = {\n  workspace = { members = [\"packages/app\"] } # ws\n}\n"
        );

        let source = r#"[tool]
uv = {
  workspace = {
    members = ["packages/app", "packages/gone"],
    sources = {
      gone = { workspace = true },
      py-app = { workspace = true },
    },
  } # ws
}
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.remove_table_entries(
            &["tool", "uv", "workspace", "sources"],
            &["gone".to_string()]
        ));
        let edited = editor.into_string();
        assert!(edited.contains("# ws"));
        let parsed: Table = edited.parse().unwrap();
        let sources = parsed["tool"]["uv"]["workspace"]["sources"]
            .as_table()
            .unwrap();
        assert_eq!(
            sources.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["py-app"]
        );

        let source = r#"[tool]
uv = {
  workspace = {
    exclude = ["packages/skipped"] # skip
  }
}
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        let edited = editor.into_string();
        assert_eq!(
            edited,
            r#"[tool]
uv = {
  workspace = {
    exclude = ["packages/skipped"], # skip
    members = ["packages/app"]
  }
}
"#
        );
        let parsed: Table = edited.parse().unwrap();
        assert_eq!(
            parsed["tool"]["uv"]["workspace"]["members"][0].as_str(),
            Some("packages/app")
        );
        assert_eq!(
            parsed["tool"]["uv"]["workspace"]["exclude"][0].as_str(),
            Some("packages/skipped")
        );
    }

    #[test]
    fn multiline_string_closing_quote_runs_do_not_swallow_following_tables() {
        let source = r#"description = '''Say 'hello''''

[tool.uv.workspace]
members = ["packages/app", "packages/gone"]
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        assert_eq!(
            editor.into_string(),
            r#"description = '''Say 'hello''''

[tool.uv.workspace]
members = ["packages/app"]
"#
        );

        let source = r#"description = """Say "hello""""

[tool.uv.workspace]
members = ["packages/app", "packages/gone"]
"#;
        let mut editor = TomlEditor::new(source).unwrap();
        assert!(editor.set_string_array(
            &["tool", "uv", "workspace"],
            "members",
            &["packages/app".to_string()]
        ));
        assert_eq!(
            editor.into_string(),
            r#"description = """Say "hello""""

[tool.uv.workspace]
members = ["packages/app"]
"#
        );
    }

    #[test]
    fn array_table_ranges_cover_many_packages_with_nested_tables() {
        let mut lock = String::from("version = 1\n");
        for index in 0..1000 {
            lock.push_str(&format!(
                "[[package]]\nname = \"pkg-{index}\"\nversion = \
                 \"1.0.0\"\n\n[package.metadata]\nrequires-dist = []\n\n"
            ));
        }
        let mut editor = TomlEditor::new(&lock).unwrap();
        let packages = editor.array_of_tables("package").unwrap();
        assert_eq!(packages.len(), 1000);
        assert!(packages[0].raw.starts_with("[[package]]\nname = \"pkg-0\""));
        assert!(packages[0].raw.contains("[package.metadata]"));
        assert!(packages[999].raw.contains("pkg-999"));
        editor
            .retain_array_of_tables("package", |table| {
                table.get("name").and_then(Value::as_str) == Some("pkg-500")
            })
            .unwrap();
        let pruned = editor.into_string();
        assert!(pruned.contains("pkg-500"));
        assert!(!pruned.contains("pkg-499"));
        assert!(!pruned.contains("pkg-0\""));
        let parsed: Table = pruned.parse().unwrap();
        assert_eq!(parsed["package"].as_array().unwrap().len(), 1);
    }
}
