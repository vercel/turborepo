use jsonc_parser::{
    CollectOptions, ParseOptions, Scanner,
    ast::{ObjectPropName, Value},
    common::Range,
    parse_to_ast,
    tokens::Token,
};
use serde_json::to_string as json_string;
use thiserror::Error;

use crate::{
    RewriteError,
    format::{
        FormattingOptions, TextEdit, apply_edit, apply_edits as apply_text_edits, with_formatting,
    },
};

/// One step in a JSON object or array path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSegment {
    Key(String),
    Index(i64),
}

impl From<&str> for PathSegment {
    fn from(value: &str) -> Self {
        Self::Key(value.to_owned())
    }
}

/// One document edit. `value_json` is the pre-serialized JSON value for a
/// `Set` edit. `None` means the caller supplied no value.
///
/// Duplicate keys follow JSON semantics: `Set` and `Rename` act on the last
/// occurrence, and `Delete` removes every occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Set {
        path: Vec<PathSegment>,
        value_json: Option<String>,
    },
    Delete {
        path: Vec<PathSegment>,
    },
    Rename {
        path: Vec<PathSegment>,
        to: Option<String>,
    },
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EditError {
    #[error("cannot {kind} {target}: {reason}")]
    InvalidEdit {
        kind: &'static str,
        target: String,
        reason: String,
    },
    #[error("{0}")]
    Message(String),
}

impl EditError {
    fn failure(kind: &'static str, path: &[PathSegment], reason: impl Into<String>) -> Self {
        Self::InvalidEdit {
            kind,
            target: path_display(path),
            reason: reason.into(),
        }
    }

    fn rename_failure(path: &[PathSegment], to: &str, reason: impl Into<String>) -> Self {
        Self::InvalidEdit {
            kind: "rename",
            target: format!(
                "{} to {}",
                path_display(path),
                json_string(to).unwrap_or_else(|_| format!("{to:?}"))
            ),
            reason: reason.into(),
        }
    }
}

/// Apply `edits` in order, each to the text the previous edit produced.
///
/// This is the formatting- and comment-preserving editor for `turbo.json`
/// hosts. The existing `set_path` and `unset_path` functions keep the compact
/// output that CLI config-file writers expect.
pub fn apply_edits(json_document_string: &str, edits: &[Edit]) -> Result<String, RewriteError> {
    let mut text = json_document_string.to_owned();
    for edit in edits {
        text = apply_edit_document(&text, edit)?;
    }
    Ok(text)
}

fn apply_edit_document(text: &str, edit: &Edit) -> Result<String, RewriteError> {
    // `jsonc-parser` only recognizes `\r\n` and `\n` as line endings, while
    // the CLI accepts lone `\r`. Replacing lone `\r` with `\n` keeps every
    // byte offset unchanged, so ranges from the parsed document still apply to
    // the original text.
    let normalized = normalize_lone_cr(text);
    let root = parse_document(&normalized)?;
    match edit {
        Edit::Set { path, value_json } => set_document(text, &root, path, value_json.as_deref()),
        Edit::Delete { path } => delete_document(text, &root, path),
        Edit::Rename { path, to } => rename_document(text, &root, path, to.as_deref()),
    }
}

fn normalize_lone_cr(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' {
            if bytes.get(index + 1) == Some(&b'\n') {
                output.push('\r');
            } else {
                output.push('\n');
            }
        } else {
            let character = text[index..].chars().next().unwrap_or('\0');
            output.push(character);
            index += character.len_utf8();
            continue;
        }
        index += 1;
    }
    output
}

fn parse_document(text: &str) -> Result<Value<'_>, RewriteError> {
    let options = ParseOptions {
        allow_comments: true,
        allow_loose_object_property_names: false,
        allow_trailing_commas: true,
    };
    let parse_result = parse_to_ast(text, &CollectOptions::default(), &options)?;
    ensure_double_quoted_strings(text)?;
    let root = parse_result.value.ok_or(RewriteError::NoRoot)?;
    if !matches!(root, Value::Object(_)) {
        return Err(RewriteError::RootIsNotObject);
    }
    Ok(root)
}

fn ensure_double_quoted_strings(text: &str) -> Result<(), RewriteError> {
    let mut scanner = Scanner::new(text);
    loop {
        match scanner.scan() {
            Ok(Some(Token::String(_))) => {
                let start = scanner.token_start();
                let end = scanner.token_end();
                if text[start..end].starts_with('\'') {
                    return Err(RewriteError::SingleQuotedString);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(error) => return Err(RewriteError::ParseError(error)),
        }
    }
}

fn set_document(
    text: &str,
    root: &Value<'_>,
    path: &[PathSegment],
    value_json: Option<&str>,
) -> Result<String, RewriteError> {
    let Some(mut value) = value_json.map(str::to_owned) else {
        return Err(EditError::failure("set", path, "a value is required").into());
    };

    let mut remaining = path.to_vec();
    let mut last_segment: Option<PathSegment> = None;
    let mut parent: Option<&Value<'_>> = None;

    while let Some(segment) = remaining.pop() {
        parent = find_node(root, &remaining);
        if parent.is_some() {
            last_segment = Some(segment);
            break;
        }
        value = match &segment {
            PathSegment::Key(key) => {
                format!("{{{}:{}}}", json_string(key)?, value)
            }
            PathSegment::Index(_) => format!("[{}]", value),
        };
        last_segment = Some(segment);
    }

    let formatting = FormattingOptions::from_text(text);

    let Some(parent) = parent else {
        let range = value_range(root);
        let edit = TextEdit {
            offset: range.start,
            length: range.end - range.start,
            content: value,
        };
        return Ok(apply_text_edits(
            text,
            &with_formatting(text, &edit, &formatting),
        ));
    };
    let Some(segment) = last_segment else {
        return Err(EditError::Message("Can not set a value without a path".to_owned()).into());
    };

    let edit = match (parent, &segment) {
        (Value::Object(object), PathSegment::Key(key)) => {
            if let Some(property) = object
                .properties
                .iter()
                .rev()
                .find(|property| property.name.as_str() == key)
            {
                let range = value_range(&property.value);
                TextEdit {
                    offset: range.start,
                    length: range.end - range.start,
                    content: value,
                }
            } else {
                let new_property = format!("{}: {}", json_string(key)?, value);
                if let Some(previous) = object.properties.last() {
                    TextEdit {
                        offset: previous.range.end,
                        length: 0,
                        content: format!(",{}", new_property),
                    }
                } else {
                    TextEdit {
                        offset: object.range.start + 1,
                        length: 0,
                        content: new_property,
                    }
                }
            }
        }
        (Value::Object(_), PathSegment::Index(_)) => {
            return Err(EditError::Message(
                "Can not add property to parent of type object".to_owned(),
            )
            .into());
        }
        (Value::Array(array), PathSegment::Index(index)) => {
            let length = array.elements.len();
            if *index == -1 {
                if let Some(previous) = array.elements.last() {
                    let range = value_range(previous);
                    TextEdit {
                        offset: range.end,
                        length: 0,
                        content: format!(",{}", value),
                    }
                } else {
                    TextEdit {
                        offset: array.range.start + 1,
                        length: 0,
                        content: value,
                    }
                }
            } else if *index < 0 {
                return Err(EditError::Message(format!(
                    "Can not modify Array index {} as length is not sufficient",
                    index
                ))
                .into());
            } else if (*index as usize) < length {
                let range = value_range(&array.elements[*index as usize]);
                TextEdit {
                    offset: range.start,
                    length: range.end - range.start,
                    content: value,
                }
            } else if length == 0 || *index == 0 {
                TextEdit {
                    offset: array.range.start + 1,
                    length: 0,
                    content: if length == 0 {
                        value
                    } else {
                        format!("{},", value)
                    },
                }
            } else {
                let insertion_index = ((*index as usize).min(length)).saturating_sub(1);
                let previous = &array.elements[insertion_index];
                let range = value_range(previous);
                TextEdit {
                    offset: range.end,
                    length: 0,
                    content: format!(",{}", value),
                }
            }
        }
        (Value::Array(_), PathSegment::Key(_)) => {
            return Err(
                EditError::Message("Can not add index to parent of type array".to_owned()).into(),
            );
        }
        (other, segment) => {
            let what = if matches!(segment, PathSegment::Key(_)) {
                "index"
            } else {
                "property"
            };
            return Err(EditError::Message(format!(
                "Can not add {} to parent of type {}",
                what,
                value_type_name(other)
            ))
            .into());
        }
    };

    let edits = with_formatting(text, &edit, &formatting);
    Ok(apply_text_edits(text, &edits))
}

fn delete_document(
    text: &str,
    root: &Value<'_>,
    path: &[PathSegment],
) -> Result<String, RewriteError> {
    if path.is_empty() {
        return Err(EditError::failure("delete", path, "the file has nothing at that path").into());
    }

    let mut intervals: Vec<(usize, usize)> = Vec::new();
    collect_delete_intervals(root, path, text, &mut intervals);
    if intervals.is_empty() {
        return Err(EditError::failure("delete", path, "the file has nothing at that path").into());
    }

    intervals.sort_by_key(|interval| interval.0);
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in intervals {
        if start >= end || end > text.len() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
            continue;
        }
        merged.push((start, end));
    }

    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in merged {
        if start > cursor {
            output.push_str(&text[cursor..start]);
        }
        cursor = cursor.max(end);
    }
    if cursor < text.len() {
        output.push_str(&text[cursor..]);
    }
    Ok(output)
}

fn collect_delete_intervals(
    value: &Value<'_>,
    path: &[PathSegment],
    text: &str,
    intervals: &mut Vec<(usize, usize)>,
) {
    let Some((first, rest)) = path.split_first() else {
        return;
    };
    match (value, first) {
        (Value::Object(object), PathSegment::Key(key)) => {
            let child_ranges: Vec<Range> =
                object.properties.iter().map(|prop| prop.range).collect();
            for (index, property) in object.properties.iter().enumerate() {
                if property.name.as_str() != key {
                    continue;
                }
                if rest.is_empty() {
                    add_delete_intervals(text, object.range.start, &child_ranges, index, intervals);
                } else {
                    collect_delete_intervals(&property.value, rest, text, intervals);
                }
            }
        }
        (Value::Array(array), PathSegment::Index(index)) => {
            if *index < 0 {
                return;
            }
            let index = *index as usize;
            let Some(element) = array.elements.get(index) else {
                return;
            };
            if rest.is_empty() {
                let child_ranges: Vec<Range> = array.elements.iter().map(value_range).collect();
                add_delete_intervals(text, array.range.start, &child_ranges, index, intervals);
            } else {
                collect_delete_intervals(element, rest, text, intervals);
            }
        }
        _ => {}
    }
}

fn add_delete_intervals(
    text: &str,
    parent_start: usize,
    siblings: &[Range],
    child_index: usize,
    intervals: &mut Vec<(usize, usize)>,
) {
    let Some(child) = siblings.get(child_index) else {
        return;
    };
    let previous = child_index
        .checked_sub(1)
        .and_then(|index| siblings.get(index));
    let comma_before = previous.and_then(|previous| comma_at(text, previous.end));
    let after_previous = match previous {
        Some(previous) => comma_before.unwrap_or(previous.end) + 1,
        None => parent_start + 1,
    };
    let Some(between) = text.get(after_previous..child.start) else {
        return;
    };
    let start = after_previous + leading_skip(between);
    let after_child = child.end;
    let comma_after = comma_at(text, after_child);
    let end = match comma_after {
        Some(comma) => trailing_line_end(text, comma + 1),
        None => trailing_line_end(text, after_child),
    };
    intervals.push((start, end));
    if comma_after.is_none()
        && let Some(comma_before) = comma_before
    {
        intervals.push((comma_before, comma_before + 1));
    }
}

fn leading_skip(between: &str) -> usize {
    let line_break = first_line_break_outside_comments(between);
    if line_break != -1 {
        let line_break = line_break as usize;
        let bytes = between.as_bytes();
        let crlf =
            bytes.get(line_break) == Some(&b'\r') && bytes.get(line_break + 1) == Some(&b'\n');
        return line_break + if crlf { 2 } else { 1 };
    }
    match between.rfind("*/") {
        Some(comment_end) => comment_end + 2,
        None => 0,
    }
}

fn first_line_break_outside_comments(text: &str) -> isize {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes.get(index..index + 2) == Some(b"//") {
            while index < bytes.len() && bytes[index] != b'\n' && bytes[index] != b'\r' {
                index += 1;
            }
            return if index < bytes.len() {
                index as isize
            } else {
                -1
            };
        }
        if bytes.get(index..index + 2) == Some(b"/*") {
            match find_block_comment_end(bytes, index + 2) {
                Some(end) => {
                    index = end + 2;
                    continue;
                }
                None => return -1,
            }
        }
        if bytes[index] == b'\n' || bytes[index] == b'\r' {
            return index as isize;
        }
        index += 1;
    }
    -1
}

fn comma_at(text: &str, offset: usize) -> Option<usize> {
    let slice = text.get(offset..)?;
    let mut scanner = Scanner::new(slice);
    loop {
        match scanner.scan().ok()? {
            Some(Token::CommentLine(_) | Token::CommentBlock(_)) => {}
            Some(Token::Comma) => return Some(offset + scanner.token_start()),
            _ => return None,
        }
    }
}

fn trailing_line_end(text: &str, offset: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = offset;
    while matches!(bytes.get(index), Some(b' ' | b'\t')) {
        index += 1;
    }
    if bytes.get(index..index + 2) == Some(b"//") {
        let mut end = index + 2;
        while end < bytes.len() && bytes[end] != b'\n' && bytes[end] != b'\r' {
            end += 1;
        }
        if end == bytes.len() {
            return end;
        }
        let crlf = bytes.get(end) == Some(&b'\r') && bytes.get(end + 1) == Some(&b'\n');
        return end + if crlf { 2 } else { 1 };
    }
    if bytes.get(index..index + 2) == Some(b"/*") {
        let Some(comment_end) = find_block_comment_end(bytes, index + 2) else {
            return offset;
        };
        let mut after = comment_end + 2;
        while matches!(bytes.get(after), Some(b' ' | b'\t')) {
            after += 1;
        }
        if bytes.get(after..after + 2) == Some(b"\r\n") {
            return after + 2;
        }
        if matches!(bytes.get(after), Some(b'\n' | b'\r')) {
            return after + 1;
        }
        return offset;
    }
    if bytes.get(index..index + 2) == Some(b"\r\n") {
        return index + 2;
    }
    if bytes.get(index) == Some(&b'\n') {
        return index + 1;
    }
    offset
}

fn find_block_comment_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    while index + 1 < bytes.len() {
        if bytes[index] == b'*' && bytes[index + 1] == b'/' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn rename_document(
    text: &str,
    root: &Value<'_>,
    path: &[PathSegment],
    to: Option<&str>,
) -> Result<String, RewriteError> {
    let Some(to) = to else {
        return Err(EditError::failure("rename", path, "a target name is required").into());
    };
    let Some((last, parent_path)) = path.split_last() else {
        return Err(EditError::rename_failure(path, to, "a rename needs the name of a key").into());
    };
    let PathSegment::Key(from) = last else {
        return Err(EditError::rename_failure(path, to, "a rename needs the name of a key").into());
    };
    let Some(parent) = find_node(root, parent_path) else {
        return Err(EditError::rename_failure(
            path,
            to,
            format!("the file has no key named {} there", json_string(from)?),
        )
        .into());
    };
    let Value::Object(object) = parent else {
        return Err(EditError::rename_failure(
            path,
            to,
            format!("the file has no key named {} there", json_string(from)?),
        )
        .into());
    };
    let Some((target_index, property)) = object
        .properties
        .iter()
        .enumerate()
        .rev()
        .find(|(_, property)| property.name.as_str() == from.as_str())
    else {
        return Err(EditError::rename_failure(
            path,
            to,
            format!("the file has no key named {} there", json_string(from)?),
        )
        .into());
    };
    let has_conflict = object
        .properties
        .iter()
        .enumerate()
        .any(|(index, property)| index != target_index && property.name.as_str() == to);
    if has_conflict {
        return Err(EditError::rename_failure(
            path,
            to,
            format!(
                "{} already has a key named {}",
                path_display(parent_path),
                json_string(to)?
            ),
        )
        .into());
    }
    let key_range = match &property.name {
        ObjectPropName::String(literal) => literal.range,
        ObjectPropName::Word(word) => word.range,
    };
    let edit = TextEdit {
        offset: key_range.start,
        length: key_range.end - key_range.start,
        content: json_string(to)?,
    };
    Ok(apply_edit(text, &edit))
}

fn find_node<'a>(root: &'a Value<'a>, path: &[PathSegment]) -> Option<&'a Value<'a>> {
    let mut current = root;
    for segment in path {
        current = match (current, segment) {
            (Value::Object(object), PathSegment::Key(key)) => {
                &object
                    .properties
                    .iter()
                    .rev()
                    .find(|property| property.name.as_str() == key)?
                    .value
            }
            (Value::Array(array), PathSegment::Index(index)) => {
                if *index < 0 {
                    return None;
                }
                array.elements.get(*index as usize)?
            }
            _ => return None,
        };
    }
    Some(current)
}

pub(crate) fn path_display(path: &[PathSegment]) -> String {
    if path.is_empty() {
        return "(root)".to_owned();
    }
    path.iter()
        .map(|segment| match segment {
            PathSegment::Key(key) => key.clone(),
            PathSegment::Index(index) => index.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn value_range(value: &Value<'_>) -> Range {
    match value {
        Value::StringLit(literal) => literal.range,
        Value::NumberLit(literal) => literal.range,
        Value::BooleanLit(literal) => literal.range,
        Value::Object(literal) => literal.range,
        Value::Array(literal) => literal.range,
        Value::NullKeyword(literal) => literal.range,
    }
}

fn value_type_name(value: &Value<'_>) -> &'static str {
    match value {
        Value::StringLit(_) => "string",
        Value::NumberLit(_) => "number",
        Value::BooleanLit(_) => "boolean",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
        Value::NullKeyword(_) => "null",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use pretty_assertions::assert_str_eq;

    use super::*;

    fn key(value: &str) -> PathSegment {
        PathSegment::Key(value.to_owned())
    }

    fn index(value: i64) -> PathSegment {
        PathSegment::Index(value)
    }

    fn set(text: &str, path: Vec<PathSegment>, value: &str) -> String {
        apply_edits(
            text,
            &[Edit::Set {
                path,
                value_json: Some(value.to_owned()),
            }],
        )
        .unwrap()
    }

    fn delete(text: &str, path: Vec<PathSegment>) -> String {
        apply_edits(text, &[Edit::Delete { path }]).unwrap()
    }

    fn rename(text: &str, path: Vec<PathSegment>, to: &str) -> String {
        apply_edits(
            text,
            &[Edit::Rename {
                path,
                to: Some(to.to_owned()),
            }],
        )
        .unwrap()
    }

    #[test]
    fn renames_a_key_without_moving_it_or_touching_comments() {
        let text = r#"{
  // The name this key had in 1.x
  "pipeline": {
    "build": {
      "dependsOn": ["^build"]
    }
  },
  "ui": "tui"
}"#;
        let expected = r#"{
  // The name this key had in 1.x
  "tasks": {
    "build": {
      "dependsOn": ["^build"]
    }
  },
  "ui": "tui"
}"#;
        assert_str_eq!(rename(text, vec![key("pipeline")], "tasks"), expected);
    }

    #[test]
    fn renames_a_key_inside_a_task() {
        assert_str_eq!(
            rename(
                r#"{"tasks": {"build": {"outputMode": "new-only"}}}"#,
                vec![key("tasks"), key("build"), key("outputMode")],
                "outputLogs"
            ),
            r#"{"tasks": {"build": {"outputLogs": "new-only"}}}"#
        );
    }

    #[test]
    fn rename_rejects_conflict_and_missing_paths() {
        let conflict = apply_edits(
            r#"{"pipeline": {}, "tasks": {}}"#,
            &[Edit::Rename {
                path: vec![key("pipeline")],
                to: Some("tasks".to_owned()),
            }],
        )
        .unwrap_err();
        assert!(
            conflict
                .to_string()
                .contains("already has a key named \"tasks\"")
        );

        let missing = apply_edits(
            r#"{"tasks": {}}"#,
            &[Edit::Rename {
                path: vec![key("pipeline")],
                to: Some("tasks".to_owned()),
            }],
        )
        .unwrap_err();
        assert!(missing.to_string().contains("no key named \"pipeline\""));

        let delete_missing = apply_edits(
            r#"{"tasks": {}}"#,
            &[Edit::Delete {
                path: vec![key("pipeline")],
            }],
        )
        .unwrap_err();
        assert!(delete_missing.to_string().contains("nothing at that path"));
    }

    #[test]
    fn set_rejects_a_missing_value() {
        let error = apply_edits(
            r#"{"cache": true}"#,
            &[Edit::Set {
                path: vec![key("cache")],
                value_json: None,
            }],
        )
        .unwrap_err();
        assert!(error.to_string().contains("a value is required"));
    }

    #[test]
    fn deletes_a_key_with_the_comment_that_documents_it() {
        let text = r#"{
  // Removed in 2.0
  "outputMode": "new-only",
  "tasks": {}
}"#;
        assert_str_eq!(
            delete(text, vec![key("outputMode")]),
            r#"{
  "tasks": {}
}"#
        );
    }

    #[test]
    fn delete_keeps_comments_belonging_to_neighbours() {
        assert_str_eq!(
            delete(
                r#"{
  "tasks": {},
  // Variables used by all tasks
  "globalEnv": ["CI"]
}"#,
                vec![key("tasks")]
            ),
            r#"{
  // Variables used by all tasks
  "globalEnv": ["CI"]
}"#
        );

        assert_str_eq!(
            delete(
                r#"{
  "globalEnv": ["CI"], // Variables used by all tasks
  "tasks": {}
}"#,
                vec![key("tasks")]
            ),
            r#"{
  "globalEnv": ["CI"] // Variables used by all tasks
}"#
        );
    }

    #[test]
    fn delete_handles_commas_comments_and_arrays() {
        assert_str_eq!(
            delete(
                r#"{
  "cache": false,
  "tasks": {}
}"#,
                vec![key("tasks")]
            ),
            r#"{
  "cache": false
}"#
        );

        assert_str_eq!(
            delete(
                r#"{
  "tasks": {},
  "experimentalUI": true // removed UI flag
}"#,
                vec![key("experimentalUI")]
            ),
            r#"{
  "tasks": {}
}"#
        );

        assert_str_eq!(
            delete(
                "{\r \"experimentalUI\": true, // legacy\r \"tasks\": {}\r}\r",
                vec![key("experimentalUI")]
            ),
            "{\r \"tasks\": {}\r}\r"
        );

        assert_str_eq!(
            delete(
                r#"{
  "outputMode": "new-only", // removed output mode
  "tasks": {}
}"#,
                vec![key("outputMode")]
            ),
            r#"{
  "tasks": {}
}"#
        );

        assert_str_eq!(
            delete(
                r#"{
  "tasks": {},
  "experimentalUI": true /* removed UI flag */
}"#,
                vec![key("experimentalUI")]
            ),
            r#"{
  "tasks": {}
}"#
        );

        assert_str_eq!(
            delete(
                r#"{
  "cache": false,
  "tasks": {},
  "globalEnv": ["CI"]
}"#,
                vec![key("tasks")]
            ),
            r#"{
  "cache": false,
  "globalEnv": ["CI"]
}"#
        );

        assert_str_eq!(
            delete(
                r#"{
  "globalEnv": [
    "CI",
    "UNORDERED",
    "CI_2"
  ]
}"#,
                vec![key("globalEnv"), index(1)]
            ),
            r#"{
  "globalEnv": [
    "CI",
    "CI_2"
  ]
}"#
        );

        assert_str_eq!(
            delete(
                r#"{ "cache": false, /* retained
setting explanation */ "tasks": {} }"#,
                vec![key("tasks")]
            ),
            r#"{ "cache": false /* retained
setting explanation */ }"#
        );
    }

    #[test]
    fn set_replaces_values_and_formats_new_children() {
        assert_str_eq!(
            set(r#"{"cache": true}"#, vec![key("cache")], "false"),
            r#"{"cache": false}"#
        );

        assert_str_eq!(
            set(
                "{\n    \"tasks\": {\n        \"build\": {}\n    }\n}",
                vec![key("tasks"), key("build"), key("outputs")],
                r#"["dist/**"]"#
            ),
            "{\n    \"tasks\": {\n        \"build\": {\n            \"outputs\": [\n                \"dist/**\"\n            ]\n        }\n    }\n}"
        );

        assert_str_eq!(
            set(
                "{\n\t\"tasks\": {}\n}",
                vec![key("tasks"), key("build")],
                "{}"
            ),
            "{\n\t\"tasks\": {\n\t\t\"build\": {}\n\t}\n}"
        );

        assert_str_eq!(
            set(
                "{\r\n  \"tasks\": {}\r\n}",
                vec![key("tasks"), key("build")],
                "{}"
            ),
            "{\r\n  \"tasks\": {\r\n    \"build\": {}\r\n  }\r\n}"
        );
    }

    #[test]
    fn edits_apply_in_order() {
        let result = apply_edits(
            r#"{
  "pipeline": {
    "build": {}
  }
}"#,
            &[
                Edit::Rename {
                    path: vec![key("pipeline")],
                    to: Some("tasks".to_owned()),
                },
                Edit::Set {
                    path: vec![key("tasks"), key("build"), key("outputs")],
                    value_json: Some(r#"["dist/**"]"#.to_owned()),
                },
            ],
        )
        .unwrap();
        assert_str_eq!(
            result,
            r#"{
  "tasks": {
    "build": {
      "outputs": [
        "dist/**"
      ]
    }
  }
}"#
        );
    }

    #[test]
    fn duplicate_keys_follow_the_documented_policy() {
        assert_str_eq!(
            set(r#"{"a": 1, "a": 2}"#, vec![key("a")], "3"),
            r#"{"a": 1, "a": 3}"#
        );
        assert_str_eq!(
            rename(r#"{"a": 1, "a": 2}"#, vec![key("a")], "b"),
            r#"{"a": 1, "b": 2}"#
        );
        assert_str_eq!(delete(r#"{"a": 1, "a": 2}"#, vec![key("a")]), "{}");
        assert_str_eq!(
            delete(
                r#"{ "before": {}, "tags": { "id": "one" }, "tags": { "id": "two" }, "after": {} }"#,
                vec![key("tags"), key("id")]
            ),
            r#"{ "before": {}, "tags": { }, "tags": { }, "after": {} }"#
        );
    }

    #[test]
    fn array_operations_match_the_document_shape() {
        assert_str_eq!(
            set(
                "{\n  \"globalEnv\": [\"A\"]\n}",
                vec![key("globalEnv"), index(1)],
                "\"B\""
            ),
            "{\n  \"globalEnv\": [\n    \"A\",\n    \"B\"\n  ]\n}"
        );
        assert_str_eq!(
            set(
                "{\n  \"globalEnv\": [\"A\", \"B\"]\n}",
                vec![key("globalEnv"), index(1)],
                "\"C\""
            ),
            "{\n  \"globalEnv\": [\"A\", \"C\"]\n}"
        );
        assert_str_eq!(
            set(
                "{\n  \"globalEnv\": [\"A\"]\n}",
                vec![key("globalEnv"), index(-1)],
                "\"B\""
            ),
            "{\n  \"globalEnv\": [\n    \"A\",\n    \"B\"\n  ]\n}"
        );
    }

    #[test]
    fn invalid_documents_and_paths_fail() {
        for text in [
            "{ \"tasks\": [ }",
            "{'tasks': {}}",
            "{tasks: {}}",
            "[]",
            "null",
            "{\"tasks\": build}",
            "{\"cache\": NaN}",
            "{\"cache\": Infinity}",
            "{\"cache\": 0x10}",
            "{\"cache\": +1}",
            "{\"cache\": .5}",
            "{\"cache\": undefined}",
            "{\"globalEnv\": [1,,2]}",
            "{\"tasks\" {}}",
            "{} {}",
            "{\n  /* nope\n  \"tasks\": {}\n}",
            "   ",
            "// nothing",
            "/* nothing */",
        ] {
            assert!(
                apply_edits(
                    text,
                    &[Edit::Delete {
                        path: vec![key("tasks")]
                    }]
                )
                .is_err(),
                "expected invalid document to be refused: {text}"
            );
        }
        assert!(
            apply_edits(
                r#"{"a": {}}"#,
                &[Edit::Set {
                    path: vec![key("a"), index(0)],
                    value_json: Some("1".to_owned()),
                }]
            )
            .is_err()
        );
        assert!(
            apply_edits(
                r#"{"a": []}"#,
                &[Edit::Set {
                    path: vec![key("a"), key("b")],
                    value_json: Some("1".to_owned()),
                }]
            )
            .is_err()
        );
    }
    #[test]
    fn preserves_a_multiline_block_comment_after_an_insert() {
        assert_str_eq!(
            set(
                "{ \"tasks\": {} /* note\n more */ }",
                vec![key("ui")],
                "\"tui\""
            ),
            "{\n \"tasks\": {},\n \"ui\": \"tui\" /* note\n more */ }"
        );
    }

    #[test]
    fn delete_skips_comments_before_the_comma() {
        assert_str_eq!(
            delete(
                r#"{"experimentalUI":true /* note */, "tasks":{}}"#,
                vec![key("experimentalUI")]
            ),
            r#"{ "tasks":{}}"#
        );
        assert_str_eq!(
            delete(
                r#"{ "items": [1 /* one */, 2] }"#,
                vec![key("items"), index(0)]
            ),
            r#"{ "items": [ 2] }"#
        );
    }
    #[test]
    fn formatting_detects_indentation_in_cr_only_documents() {
        assert_str_eq!(
            set(
                "{\r    \"tasks\": {}\r}",
                vec![key("tasks"), key("build")],
                "{}"
            ),
            "{\r    \"tasks\": {\r        \"build\": {}\r    }\r}"
        );
        assert_str_eq!(
            set(
                "{\r\t\"tasks\": {}\r}",
                vec![key("tasks"), key("build")],
                "{}"
            ),
            "{\r\t\"tasks\": {\r\t\t\"build\": {}\r\t}\r}"
        );
        assert_str_eq!(
            set(
                "{\r    \"tasks\": {\r        \"build\": {}\r    }\r}",
                vec![key("tasks"), key("build"), key("outputs")],
                "[\"dist/**\"]"
            ),
            "{\r    \"tasks\": {\r        \"build\": {\r            \"outputs\": [\r                \"dist/**\"\r            ]\r        }\r    }\r}"
        );
    }
}
