//! Limits on a registry document, checked before the recipe reader reads it.
//! The reader renders and evaluates text from the document, and some text
//! crashes it or runs without bound:
//!
//! - Its template lexer slices by character index, so a tag that is not ASCII
//!   can panic it, and it recurses once for every nested parenthesis.
//! - A `version_constraint` is an expression that it evaluates, and an
//!   expression such as the range `0..99999999999` is built in memory.
//! - Planning tries a release name for every version prefix of a recipe, and
//!   resolution asks the network about each, so a package has few and short
//!   prefixes.
//!
//! The walk decodes the document with the reader's own YAML decoder and
//! options and visits every scalar, key or value, so no field, alias, escape,
//! or tag carries text past it that the reader would see. It refuses a tag
//! that YAML does not define, the one thing the reader decodes differently.

use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    fmt,
};

use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use turborepo_turbo_json::MAX_PACKAGE_ID_BYTES;

use super::{Position, Problem};

const MAX_TEMPLATE_BYTES: usize = 1024;
const MAX_EXPRESSION_BYTES: usize = 512;
const MAX_EXPRESSION_DEPTH: usize = 16;
const MAX_VERSION_PREFIXES: usize = 32;
const MAX_VERSION_PREFIX_BYTES: usize = 128;
pub(super) const MAX_ALIASES: usize = 4096;

/// The words and operators of the expressions in the bundled registry. A
/// catalog refresh that needs another one fails the test that loads the
/// bundled registry, and the word is added here once it is known to be safe
/// to evaluate. There is no number and no `.`, so there is no range.
const WORDS: &[&str] = &[
    "Version",
    "SemVer",
    "semver",
    "semverWithVersion",
    "trimPrefix",
    "true",
    "false",
    "not",
    "and",
    "or",
    "in",
    "contains",
    "startsWith",
    "endsWith",
    "matches",
];
const OPERATORS: &[&str] = &["==", "!=", "&&", "||", "(", ")", "[", "]", ","];
/// What one bundled `version_filter` adds to bind a list and test its items:
/// `let words = [...]; not any(words, {Version matches #})`. A filter is never
/// evaluated here. A constraint is, and nested `any` over a list takes time
/// exponential in the nesting, so a constraint cannot use these.
const FILTER_WORDS: &[&str] = &["let", "words", "any"];
const FILTER_OPERATORS: &[&str] = &["=", ";", "{", "}", "#"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Limit {
    #[error("text with a template tag has a character that is not ASCII")]
    TemplateNotAscii,
    #[error("text with a template tag is longer than {MAX_TEMPLATE_BYTES} bytes")]
    TemplateTooLong,
    #[error("a version constraint or filter is longer than {MAX_EXPRESSION_BYTES} bytes")]
    ExpressionTooLong,
    #[error("a version constraint or filter nests deeper than {MAX_EXPRESSION_DEPTH} levels")]
    ExpressionTooDeep,
    #[error(
        "a version constraint or filter uses a word or operator that turbo setup does not evaluate"
    )]
    ExpressionVocabulary,
    #[error("a package has more than {MAX_VERSION_PREFIXES} version prefixes")]
    VersionPrefixes,
    #[error("a version prefix is longer than {MAX_VERSION_PREFIX_BYTES} bytes")]
    VersionPrefixTooLong,
    #[error("a package ID is longer than {MAX_PACKAGE_ID_BYTES} bytes")]
    PackageIdTooLong,
    #[error("a registry has more than {MAX_ALIASES} aliases")]
    AliasesTooMany,
}

/// What a value is to the recipe reader, by the key it is under.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Node {
    Document,
    Packages,
    Package,
    Constraint,
    Filter,
    VersionPrefix,
    Aliases,
    AliasItem,
    Other,
}

impl Node {
    /// The value under `key`. `packages` holds the recipes only at the top of
    /// the document, which the walk checks.
    fn under(key: &str) -> Self {
        match key {
            "packages" => Self::Packages,
            "version_constraint" => Self::Constraint,
            "version_filter" => Self::Filter,
            "version_prefix" => Self::VersionPrefix,
            "aliases" => Self::Aliases,
            _ => Self::Other,
        }
    }
}

#[derive(Default)]
struct Walked {
    /// The distinct version prefixes of the package being walked.
    prefixes: Option<BTreeSet<String>>,
    /// How many alias entries the document carries, after alias expansion.
    aliases: usize,
    /// The limit that stopped the walk. The decoder's error carries only text.
    broken: Option<Limit>,
}

impl Walked {
    fn alias(&mut self) -> Result<(), Limit> {
        self.aliases = self.aliases.saturating_add(1);
        match self.aliases > MAX_ALIASES {
            true => Err(Limit::AliasesTooMany),
            false => Ok(()),
        }
    }

    fn text(&mut self, node: Node, text: &str) -> Result<(), Limit> {
        if text.contains("{{") {
            if !text.is_ascii() {
                return Err(Limit::TemplateNotAscii);
            }
            if text.len() > MAX_TEMPLATE_BYTES {
                return Err(Limit::TemplateTooLong);
            }
        }
        match (node, &mut self.prefixes) {
            (Node::Constraint, _) => expression(text, WORDS, OPERATORS),
            (Node::Filter, _) => expression(
                text,
                &[WORDS, FILTER_WORDS].concat(),
                &[OPERATORS, FILTER_OPERATORS].concat(),
            ),
            (Node::VersionPrefix, Some(prefixes)) => {
                if text.len() > MAX_VERSION_PREFIX_BYTES {
                    return Err(Limit::VersionPrefixTooLong);
                }
                prefixes.insert(text.to_owned());
                match prefixes.len() > MAX_VERSION_PREFIXES {
                    true => Err(Limit::VersionPrefixes),
                    false => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }
}

/// Whether `text` is at most the allowed length and depth and is made of only
/// `words`, `operators`, double-quoted strings, spaces, and line breaks. A
/// string ends where the reader's expression parser ends it: at the first
/// quote that no backslash escapes.
fn expression(text: &str, words: &[&str], operators: &[&str]) -> Result<(), Limit> {
    if text.len() > MAX_EXPRESSION_BYTES {
        return Err(Limit::ExpressionTooLong);
    }
    let mut depth = 0usize;
    let mut rest = text.as_bytes();
    loop {
        rest = match rest {
            [] => return Ok(()),
            [b' ' | b'\n', rest @ ..] => rest,
            [b'"', string @ ..] => {
                let mut string = string;
                loop {
                    string = match string {
                        [b'"', rest @ ..] => break rest,
                        [b'\\', _, string @ ..] => string,
                        [] | [b'\\' | b'\n' | b'\r', ..] => {
                            return Err(Limit::ExpressionVocabulary);
                        }
                        [_, string @ ..] => string,
                    };
                }
            }
            [b'A'..=b'Z' | b'a'..=b'z' | b'_', ..] => {
                let word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
                let end = rest.iter().position(|byte| !word(byte));
                let (word, rest) = rest.split_at(end.unwrap_or(rest.len()));
                if !words.iter().any(|known| known.as_bytes() == word) {
                    return Err(Limit::ExpressionVocabulary);
                }
                rest
            }
            _ => {
                let operator = operators.iter().find(|op| rest.starts_with(op.as_bytes()));
                let Some(operator) = operator else {
                    return Err(Limit::ExpressionVocabulary);
                };
                match *operator {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    _ => {}
                }
                if depth > MAX_EXPRESSION_DEPTH {
                    return Err(Limit::ExpressionTooDeep);
                }
                &rest[operator.len()..]
            }
        };
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum KeyId {
    Null,
    Bool(bool),
    I64(i64),
    I128(i128),
    U64(u64),
    U128(u128),
    F64(u64),
    Str(String),
    Bytes(Vec<u8>),
}

struct WalkValue {
    node: Node,
    key: Option<KeyId>,
}

impl WalkValue {
    fn value(node: Node) -> Self {
        Self { node, key: None }
    }
}

struct Walk<'a> {
    walked: &'a mut Walked,
    node: Node,
}

impl Walk<'_> {
    fn at(&mut self, node: Node) -> Walk<'_> {
        Walk {
            walked: self.walked,
            node,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Walk<'_> {
    /// What the value under this scalar is when the scalar is a key.
    type Value = WalkValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<WalkValue, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Walk<'_> {
    type Value = WalkValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a YAML value")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<WalkValue, E> {
        match self.walked.text(self.node, text) {
            Ok(()) => Ok(WalkValue {
                node: Node::under(text),
                key: Some(KeyId::Str(text.to_owned())),
            }),
            Err(limit) => {
                self.walked.broken = Some(limit);
                Err(E::custom(limit))
            }
        }
    }

    fn visit_string<E: de::Error>(self, text: String) -> Result<WalkValue, E> {
        match self.walked.text(self.node, &text) {
            Ok(()) => {
                let node = Node::under(&text);
                Ok(WalkValue {
                    node,
                    key: Some(KeyId::Str(text)),
                })
            }
            Err(limit) => {
                self.walked.broken = Some(limit);
                Err(E::custom(limit))
            }
        }
    }

    fn visit_bool<E>(self, value: bool) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::Bool(value)),
        })
    }

    fn visit_i64<E>(self, value: i64) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::I64(value)),
        })
    }

    fn visit_i128<E>(self, value: i128) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::I128(value)),
        })
    }

    fn visit_u64<E>(self, value: u64) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::U64(value)),
        })
    }

    fn visit_u128<E>(self, value: u128) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::U128(value)),
        })
    }

    fn visit_f64<E>(self, value: f64) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::F64(value.to_bits())),
        })
    }

    fn visit_bytes<E>(self, value: &[u8]) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::Bytes(value.to_vec())),
        })
    }

    fn visit_unit<E>(self) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::Null),
        })
    }

    fn visit_none<E>(self) -> Result<WalkValue, E> {
        Ok(WalkValue {
            node: Node::Other,
            key: Some(KeyId::Null),
        })
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<WalkValue, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<WalkValue, D::Error> {
        deserializer.deserialize_any(self)
    }

    fn visit_enum<A: de::EnumAccess<'de>>(self, _data: A) -> Result<WalkValue, A::Error> {
        Err(de::Error::custom("YAML tag is not supported"))
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<WalkValue, A::Error> {
        let item = match self.node {
            Node::Packages => Node::Package,
            Node::Aliases => Node::AliasItem,
            _ => Node::Other,
        };
        while seq.next_element_seed(self.at(item))?.is_some() {}
        Ok(WalkValue::value(Node::Other))
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<WalkValue, A::Error> {
        if self.node == Node::AliasItem
            && let Err(limit) = self.walked.alias()
        {
            self.walked.broken = Some(limit);
            return Err(<A::Error as de::Error>::custom(limit));
        }
        let package = self.node == Node::Package;
        if package {
            self.walked.prefixes = Some(BTreeSet::new());
        }
        let mut keys = HashSet::new();
        while let Some(key) = map.next_key_seed(self.at(Node::Other))? {
            if let Some(id) = key.key
                && !keys.insert(id)
            {
                return Err(<A::Error as de::Error>::custom("duplicate key"));
            }
            let value = match key.node {
                Node::Packages if self.node != Node::Document => Node::Other,
                value => value,
            };
            map.next_value_seed(self.at(value))?;
        }
        if package {
            self.walked.prefixes = None;
        }
        Ok(WalkValue::value(Node::Other))
    }
}

/// Checks `yaml` against the limits. A fault names its kind and where the
/// decoder was, never the text.
pub(super) fn check(yaml: &str) -> Result<(), Problem> {
    let mut walked = Walked::default();
    let walk = Walk {
        walked: &mut walked,
        node: Node::Document,
    };
    let result = walk.deserialize(serde_yaml_ng::Deserializer::from_str(yaml));
    match (result, walked.broken) {
        (Ok(_), _) => Ok(()),
        (Err(error), Some(limit)) => Err(Problem::Limit {
            limit,
            at: Position::of(&error),
        }),
        (Err(error), None) => Err(Problem::Malformed {
            at: Position::of(&error),
        }),
    }
}

/// Decodes `!!binary` scalars into the UTF-8 strings the recipe reader would
/// see, so both the limits walk and the recipe parser read the same values.
pub(super) fn decode_binary(yaml: &str) -> Result<Cow<'_, str>, Problem> {
    if !yaml.contains("!!binary") {
        return Ok(Cow::Borrowed(yaml));
    }
    let lines: Vec<&str> = yaml.split_inclusive('\n').collect();
    let mut out: Option<String> = None;
    let mut block_indent: Option<usize> = None;
    let mut flow_depth = 0usize;
    let mut index = 0;
    let mut index_offset = 0usize;
    while index < lines.len() {
        let line = lines[index];
        if let Some(active) = block_indent {
            let indent = leading_spaces(line);
            if line.trim().is_empty() || indent > active {
                if let Some(out) = out.as_mut() {
                    out.push_str(line);
                }
                index_offset += line.len();
                index += 1;
                continue;
            }
            block_indent = None;
        }
        let (mut positions, mut line_end_flow_depth) = tag_positions(line, flow_depth);
        if positions.is_empty() {
            if let Some(out) = out.as_mut() {
                out.push_str(line);
            }
            if let Some(active) = block_scalar_parent_indent(line) {
                block_indent = Some(active);
            }
            flow_depth = line_end_flow_depth;
            index_offset += line.len();
            index += 1;
            continue;
        }
        let mut current_index = index;
        let mut current_line = line;
        let mut current_line_end = current_line.trim_end_matches(['\r', '\n']).len();
        let mut active_indent = node_parent_indent(current_line);
        let mut cursor = 0usize;
        let mut pos_index = 0usize;
        let mut pending_newlines = String::new();
        while pos_index < positions.len() {
            let (at, tag_flow_depth) = positions[pos_index];
            pos_index += 1;
            if at < cursor {
                continue;
            }
            let line_no = current_index + 1;
            let after = &current_line[at + "!!binary".len()..];
            let trimmed = after.trim_start_matches([' ', '\t']);
            let value_start = at + "!!binary".len() + (after.len() - trimmed.len());
            let trimmed_eol = if value_start <= current_line_end {
                &current_line[value_start..current_line_end]
            } else {
                ""
            };
            let mut is_block = false;
            let (value_text, consumed, token_end) = if let Some(rest) = trimmed.strip_prefix('"') {
                let Some((value, consumed, suffix)) =
                    quoted_binary_value(&lines, current_index, rest, '"')
                else {
                    return Err(malformed(line_no, current_line, at));
                };
                (value, consumed, suffix)
            } else if let Some(rest) = trimmed.strip_prefix('\'') {
                let Some((value, consumed, suffix)) =
                    quoted_binary_value(&lines, current_index, rest, '\'')
                else {
                    return Err(malformed(line_no, current_line, at));
                };
                (value, consumed, suffix)
            } else if trimmed_eol.starts_with('|')
                || trimmed_eol.starts_with('>')
                || trimmed_eol.is_empty()
            {
                is_block = true;
                let mut block = String::new();
                let mut used = 1;
                while current_index + used < lines.len() {
                    let next = lines[current_index + used];
                    let next_indent = leading_spaces(next);
                    if next.trim().is_empty() {
                        block.push('\n');
                        used += 1;
                    } else if next_indent > active_indent {
                        block.push_str(next.trim());
                        block.push('\n');
                        used += 1;
                    } else {
                        break;
                    }
                }
                (block, used, current_line_end)
            } else {
                let plain_limit = positions
                    .get(pos_index)
                    .map_or(trimmed_eol.len(), |&(next, _)| {
                        next.saturating_sub(value_start).min(trimmed_eol.len())
                    });
                plain_binary_value(
                    &lines,
                    current_index,
                    active_indent,
                    trimmed_eol,
                    plain_limit,
                    value_start,
                )
            };
            let bytes =
                decode_base64(&value_text).map_err(|()| malformed(line_no, current_line, at))?;
            let decoded =
                String::from_utf8(bytes).map_err(|_| malformed(line_no, current_line, at))?;
            let out = out.get_or_insert_with(|| yaml[..index_offset].to_owned());
            out.push_str(&current_line[cursor..at]);
            out.push_str(&yaml_quote(&decoded));
            if !is_block {
                if consumed == 1 {
                    cursor = token_end;
                    continue;
                }
                let last_index = current_index + consumed - 1;
                for offset in 0..consumed - 1 {
                    push_line_ending(&mut pending_newlines, lines[current_index + offset]);
                }
                current_index = last_index;
                current_line = lines[last_index];
                current_line_end = current_line.trim_end_matches(['\r', '\n']).len();
                active_indent = node_parent_indent(current_line);
                cursor = token_end;
                let suffix = &current_line[cursor..];
                let (suffix_positions, suffix_end_flow_depth) =
                    tag_positions(suffix, tag_flow_depth);
                positions = suffix_positions
                    .into_iter()
                    .map(|(at, depth)| (cursor + at, depth))
                    .collect();
                line_end_flow_depth = suffix_end_flow_depth;
                pos_index = 0;
                continue;
            }
            for offset in 0..consumed {
                push_line_ending(&mut pending_newlines, lines[current_index + offset]);
            }
            cursor = current_line.len();
            current_index += consumed - 1;
            pos_index = positions.len();
        }
        if let Some(out) = out.as_mut() {
            out.push_str(&current_line[cursor..]);
            out.push_str(&pending_newlines);
        }
        flow_depth = line_end_flow_depth;
        for consumed_line in &lines[index..=current_index] {
            index_offset += consumed_line.len();
        }
        index = current_index + 1;
    }
    Ok(match out {
        Some(out) => Cow::Owned(out),
        None => Cow::Borrowed(yaml),
    })
}

fn push_line_ending(out: &mut String, line: &str) {
    if line.ends_with("\r\n") {
        out.push_str("\r\n");
    } else if line.ends_with('\n') {
        out.push('\n');
    }
}

fn malformed(line_no: usize, line: &str, at: usize) -> Problem {
    Problem::Malformed {
        at: Some(Position {
            line: line_no as u64,
            column: line[..at].chars().count() as u64 + 1,
        }),
    }
}

fn leading_spaces(line: &str) -> usize {
    line.as_bytes().iter().take_while(|&&b| b == b' ').count()
}

fn node_parent_indent(line: &str) -> usize {
    let indent = leading_spaces(line);
    let rest = &line[indent..];
    if let Some(after_dash) = rest.strip_prefix("- ") {
        let after = after_dash.trim_start_matches([' ', '\t']);
        let extra = after_dash.len() - after.len();
        if after.starts_with("!!binary") || after.starts_with('|') || after.starts_with('>') {
            return indent;
        }
        return indent + 2 + extra;
    }
    indent
}

fn strip_yaml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn is_block_scalar_indicator(value: &str) -> bool {
    let mut chars = value.chars();
    if !matches!(chars.next(), Some('|' | '>')) {
        return false;
    }
    let mut chomp = false;
    let mut indentation = false;
    for c in chars {
        match c {
            ' ' | '\t' | '\r' | '\n' => {}
            '+' | '-' if !chomp => chomp = true,
            '1'..='9' if !indentation => indentation = true,
            _ => return false,
        }
    }
    true
}

fn block_scalar_parent_indent(line: &str) -> Option<usize> {
    let content = strip_yaml_comment(line.trim_end_matches(['\r', '\n']));
    let active = node_parent_indent(content);
    let mut rest = content.trim_start_matches([' ', '\t']);
    while let Some(after_dash) = rest.strip_prefix("- ") {
        let after = after_dash.trim_start_matches([' ', '\t']);
        if is_block_scalar_indicator(after) {
            return Some(active);
        }
        rest = after;
    }
    let bytes = rest.as_bytes();
    let mut colon = None;
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_double = true,
            b'\'' => in_single = true,
            b':' if bytes
                .get(i + 1)
                .is_none_or(|&next| matches!(next, b' ' | b'\t' | b'\r' | b'\n')) =>
            {
                colon = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let value = match colon {
        Some(colon) => rest[colon + 1..].trim_start_matches([' ', '\t']),
        None => rest,
    };
    is_block_scalar_indicator(value).then_some(active)
}

fn note_boundary_byte(b: u8, last_non_space: &mut Option<u8>, count: &mut usize) {
    if !matches!(b, b' ' | b'\t') {
        *last_non_space = Some(b);
        *count = count.saturating_add(1);
    }
}

fn tag_node_boundary(
    last_non_space: Option<u8>,
    non_space_count: usize,
    flow_depth: usize,
) -> bool {
    match last_non_space {
        None => true,
        Some(b':') => true,
        Some(b'[' | b'{' | b',' | b'?') if flow_depth > 0 => true,
        Some(b'-') if non_space_count == 1 => true,
        _ => false,
    }
}

fn tag_positions(line: &str, initial_flow_depth: usize) -> (Vec<(usize, usize)>, usize) {
    let bytes = line.as_bytes();
    let mut positions = Vec::new();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut flow_depth = initial_flow_depth;
    let mut last_non_space = None;
    let mut non_space_count = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
                    note_boundary_byte(b'\'', &mut last_non_space, &mut non_space_count);
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
                if let Some(&next) = bytes.get(i + 1) {
                    note_boundary_byte(next, &mut last_non_space, &mut non_space_count);
                }
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
                in_double = true;
            }
            b'\'' => {
                note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
                in_single = true;
            }
            b'#' => break,
            b'[' | b'{' => {
                note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
                flow_depth += 1;
            }
            b']' | b'}' => {
                note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
                flow_depth = flow_depth.saturating_sub(1);
            }
            b'!' if line[i..].starts_with("!!binary") => {
                let after = bytes.get(i + "!!binary".len()).copied();
                let ends = after.is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
                if ends && tag_node_boundary(last_non_space, non_space_count, flow_depth) {
                    positions.push((i, flow_depth));
                }
                note_boundary_byte(b, &mut last_non_space, &mut non_space_count);
            }
            _ => note_boundary_byte(b, &mut last_non_space, &mut non_space_count),
        }
        i += 1;
    }
    (positions, flow_depth)
}

fn plain_binary_end(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if matches!(b, b',' | b']' | b'}') {
            return i;
        }
        if b == b'#' && i > 0 && bytes[i - 1] == b' ' {
            return i - 1;
        }
        i += 1;
    }
    s.len()
}

fn find_quoted_end(s: &str, quote: char) -> Option<usize> {
    let quote = quote as u8;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote == b'"' && b == b'\\' {
            i += 2;
            continue;
        }
        if b == quote {
            if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

fn quoted_binary_value(
    lines: &[&str],
    index: usize,
    first: &str,
    quote: char,
) -> Option<(String, usize, usize)> {
    let mut value = String::new();
    let mut consumed = 0usize;
    let mut current = first;
    loop {
        let line = *lines.get(index + consumed)?;
        let base = line.len().checked_sub(current.len())?;
        if let Some(end) = find_quoted_end(current, quote) {
            value.push_str(&current[..end]);
            consumed += 1;
            return Some((value, consumed, base + end + 1));
        }
        value.push_str(current);
        consumed += 1;
        current = *lines.get(index + consumed)?;
    }
}

fn plain_binary_value(
    lines: &[&str],
    index: usize,
    active: usize,
    first: &str,
    first_limit: usize,
    value_start: usize,
) -> (String, usize, usize) {
    let first_part = &first[..first_limit.min(first.len())];
    let first_end = plain_binary_end(first_part);
    let mut value = first_part[..first_end].trim().to_owned();
    let mut used = 1usize;
    let mut suffix = value_start + first_end;
    let mut continuation = first_end == first_part.len() && first_limit >= first.len();
    while continuation && index + used < lines.len() {
        let next = lines[index + used];
        let next_indent = leading_spaces(next);
        if next.trim().is_empty() {
            let mut look = used + 1;
            while index + look < lines.len() && lines[index + look].trim().is_empty() {
                look += 1;
            }
            if index + look < lines.len() && leading_spaces(lines[index + look]) > active {
                used = look;
                continue;
            }
            break;
        }
        if next_indent <= active || next.trim_start_matches(' ').starts_with('#') {
            break;
        }
        let next_eol = next.trim_end_matches(['\r', '\n']);
        let content = &next_eol[next_indent..];
        let end = plain_binary_end(content);
        value.push_str(content[..end].trim());
        used += 1;
        suffix = next_indent + end;
        if end < content.len() {
            continuation = false;
        }
    }
    if continuation && used > 1 {
        let last = lines[index + used - 1];
        suffix = last.trim_end_matches(['\r', '\n']).len();
    }
    (value, used, suffix)
}

fn yaml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn decode_base64(s: &str) -> Result<Vec<u8>, ()> {
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(());
    }
    let value = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 {
            return Err(());
        }
        let a = value(chunk[0]).ok_or(())?;
        let b = value(chunk[1]).ok_or(())?;
        let c = if pad >= 2 {
            0
        } else {
            value(chunk[2]).ok_or(())?
        };
        let d = if pad >= 1 {
            0
        } else {
            value(chunk[3]).ok_or(())?
        };
        out.push((a << 2) | (b >> 4));
        if pad < 2 {
            out.push((b << 4) | (c >> 2));
        }
        if pad < 1 {
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::{
        borrow::Cow,
        time::{Duration, Instant},
    };

    use super::decode_binary;

    #[test]
    fn rejected_binary_tags_after_large_indent_are_linear() {
        let mut yaml = " ".repeat(200_000);
        yaml.push('x');
        for _ in 0..20_000 {
            yaml.push_str(" !!binary");
        }
        yaml.push('\n');
        let started = Instant::now();
        let decoded = decode_binary(&yaml).unwrap();
        assert!(matches!(decoded, Cow::Borrowed(_)));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "binary boundary scan took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn binary_tags_after_multiline_scalars_are_decoded() {
        let (first, rest) = ("aHR0cHM6Ly9lLnRl", "c3QvdG9vbA==");
        let yaml = format!(
            "packages:\n  - {{url: !!binary \"{first}\n      {rest}\", name: !!binary dG9vbA==, \
             type: http, format: raw}}\n"
        );
        let decoded = decode_binary(&yaml).unwrap();
        assert!(decoded.contains("\"https://e.test/tool\""));
        assert!(decoded.contains("\"tool\""));
        assert!(!decoded.contains("!!binary"));
    }

    #[test]
    fn binary_tags_in_multiline_flow_sequences_are_decoded() {
        let yaml = "packages:\n  - {name: tool, type: http, format: raw, url: \
                    https://e.test/tool, aliases: [\n      !!binary \"dA\n      ==\", !!binary \
                    \"dA\n      ==\"]}\n";
        let decoded = decode_binary(yaml).unwrap();
        assert_eq!(decoded.matches("\"t\"").count(), 2);
        assert!(!decoded.contains("!!binary"));
    }

    #[test]
    fn long_carriage_return_tail_with_plain_binary_nodes_is_linear() {
        let mut yaml = String::from(
            "packages:\n  - {name: tool, type: http, format: raw, url: https://e.test/tool, \
             aliases: [",
        );
        for i in 0..2_000 {
            if i > 0 {
                yaml.push_str(", ");
            }
            yaml.push_str("!!binary dA==");
        }
        yaml.push_str("]}");
        yaml.push_str(&"\r".repeat(500_000));
        yaml.push('\n');
        let started = Instant::now();
        let decoded = decode_binary(&yaml).unwrap();
        assert_eq!(decoded.matches("\"t\"").count(), 2_000);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "carriage-return tail scan took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn many_multiline_scalar_suffixes_are_linear() {
        let mut yaml = String::from(
            "packages:\n  - {name: tool, type: http, format: raw, url: https://e.test/tool, \
             aliases: [\n    !!binary \"dA\n",
        );
        for i in 0..2_000 {
            yaml.push_str("      ==\"");
            if i + 1 < 2_000 {
                yaml.push_str(", !!binary \"dA\n");
            } else {
                yaml.push_str("]}\n");
            }
        }
        let started = Instant::now();
        let decoded = decode_binary(&yaml).unwrap();
        assert_eq!(decoded.matches("\"t\"").count(), 2_000);
        assert!(!decoded.contains("!!binary"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "multiline suffix scan took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn trailing_blank_after_plain_binary_is_safe() {
        let yaml = "packages:\n  - name: tool\n    type: http\n    format: raw\n    url: !!binary \
                    aHR0cHM6Ly9lLnRlc3QvdG9vbA==\n\n";
        let decoded = decode_binary(yaml).unwrap();
        assert!(decoded.contains("\"https://e.test/tool\""));
    }

    #[test]
    fn large_indent_many_plain_binary_tags_are_linear() {
        let mut yaml = " ".repeat(2_000_000);
        yaml.push_str("- {aliases: [");
        for i in 0..2_000 {
            if i > 0 {
                yaml.push_str(", ");
            }
            yaml.push_str("{name: !!binary dA==}");
        }
        yaml.push_str("]}\n");
        let started = Instant::now();
        let decoded = decode_binary(&yaml).unwrap();
        assert_eq!(decoded.matches("\"t\"").count(), 2_000);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "large indentation scan took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn many_blank_plain_continuations_are_linear() {
        let mut yaml = String::from(
            "packages:\n  - name: tool\n    type: http\n    format: raw\n    url: !!binary \
             aHR0cHM6Ly9lLnRl\n",
        );
        yaml.push_str(&"\n".repeat(30_000));
        yaml.push_str("      c3QvdG9vbA==\n");
        let started = Instant::now();
        let decoded = decode_binary(&yaml).unwrap();
        assert!(decoded.contains("\"https://e.test/tool\""));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "blank continuation scan took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn many_binary_tags_on_one_flow_line_are_linear() {
        let mut yaml = String::from(
            "packages:\n  - {name: tool, type: http, format: raw, url: https://e.test/tool, \
             aliases: [",
        );
        for i in 0..10_000 {
            if i > 0 {
                yaml.push_str(", ");
            }
            yaml.push_str("!!binary dA==");
        }
        yaml.push_str("]}\n");
        let started = Instant::now();
        let decoded = decode_binary(&yaml).unwrap();
        assert_eq!(decoded.matches("\"t\"").count(), 10_000);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "same-line binary scan took {:?}",
            started.elapsed()
        );
    }
}
