use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    fmt,
};

use super::{DependencyMeta, de::Entry};

const PARALLEL_PARSE_MIN_BYTES: usize = 256 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_ALIAS_EXPANSION_BYTES: usize = 8 * 1024 * 1024;
const NODE_OVERHEAD: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    message: String,
    line: Option<usize>,
    column: Option<usize>,
}

impl ParseError {
    pub(crate) fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            line: None,
            column: None,
        }
    }

    fn at(message: impl Into<String>, input: &str, pos: usize) -> Self {
        let (line, column) = line_column(input, pos);
        Self {
            message: message.into(),
            line: Some(line),
            column: Some(column),
        }
    }

    fn with_line_offset(self, offset: usize) -> Self {
        if offset == 0 {
            return self;
        }
        let line = match self.line {
            Some(line) => Some(line + offset),
            None if self.column.is_some() => Some(offset + 1),
            None => None,
        };
        Self {
            message: self.message,
            line,
            column: self.column,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        match (self.line, self.column) {
            (Some(line), Some(column)) => write!(f, " at line {line} column {column}"),
            (Some(line), None) => write!(f, " at line {line}"),
            _ => Ok(()),
        }
    }
}

impl std::error::Error for ParseError {}

fn line_column(input: &str, pos: usize) -> (usize, usize) {
    let bytes = input.as_bytes();
    let end = pos.min(bytes.len());
    let mut line = 1usize;
    let mut column = 1usize;
    let mut i = 0usize;
    while i < end {
        match bytes[i] {
            b'\r' => {
                if i + 1 < end && bytes[i + 1] == b'\n' {
                    i += 1;
                }
                line += 1;
                column = 1;
            }
            b'\n' => {
                line += 1;
                column = 1;
            }
            byte if byte & 0xC0 != 0x80 => column += 1,
            _ => {}
        }
        i += 1;
    }
    (line, column)
}

pub(crate) fn parse(input: &str) -> Result<BTreeMap<String, Entry>, ParseError> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    if input.len() >= PARALLEL_PARSE_MIN_BYTES
        && let Some(chunks) = chunked(input)
    {
        use rayon::prelude::*;
        let parsed = chunks
            .into_par_iter()
            .map(|chunk| {
                parse_chunk(&input[chunk.start..chunk.end], 0)
                    .map_err(|error| error.with_line_offset(chunk.line_offset))
                    .map(|entries| entries.into_iter().collect::<BTreeMap<_, _>>())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut entries = BTreeMap::new();
        for mut chunk in parsed {
            entries.append(&mut chunk);
        }
        return Ok(entries);
    }
    parse_document(input, 0)
}

fn parse_document(input: &str, base_line: usize) -> Result<BTreeMap<String, Entry>, ParseError> {
    let mut parser = Parser::new(input);
    parser
        .parse_document()
        .map_err(|error| error.with_line_offset(base_line))
}

fn parse_chunk(input: &str, base_line: usize) -> Result<Vec<(String, Entry)>, ParseError> {
    let mut parser = Parser::new(input);
    let result = parser.parse_simple_entries();
    result.map_err(|error| error.with_line_offset(base_line))
}

struct Chunk {
    start: usize,
    end: usize,
    line_offset: usize,
}

fn chunked(input: &str) -> Option<Vec<Chunk>> {
    use rayon::prelude::*;
    let threads = rayon::current_num_threads().max(2) * 2;
    let mut windows: Vec<(usize, usize)> = Vec::with_capacity(threads);
    let mut start = 0usize;
    for index in 1..threads {
        let target = input.len() * index / threads;
        if target <= start {
            continue;
        }
        let split = match memchr::memchr(b'\n', &input.as_bytes()[target..]) {
            Some(offset) => target + offset + 1,
            None => input.len(),
        };
        if split >= input.len() {
            break;
        }
        if split > start {
            windows.push((start, split));
            start = split;
        }
    }
    if start < input.len() {
        windows.push((start, input.len()));
    }
    if windows.len() < 2 {
        return None;
    }
    let scans = windows
        .into_par_iter()
        .map(|(begin, end)| scan_window(input, begin, end))
        .collect::<Option<Vec<_>>>()?;

    let mut starts: Vec<(usize, usize)> = vec![(0, 0)];
    let mut base_line = 0usize;
    let scan_count = scans.len();
    for (index, scan) in scans.into_iter().enumerate() {
        if index + 1 < scan_count
            && let Some((pos, local_line)) = scan.boundary
            && pos > 0
        {
            starts.push((pos, base_line + local_line));
        }
        base_line += scan.lines;
    }
    if starts.len() < 2 {
        return None;
    }
    let mut chunks = Vec::with_capacity(starts.len());
    for index in 0..starts.len() {
        let start = starts[index].0;
        let end = starts
            .get(index + 1)
            .map(|next| next.0)
            .unwrap_or(input.len());
        if start < end {
            chunks.push(Chunk {
                start,
                end,
                line_offset: starts[index].1,
            });
        }
    }
    if chunks.len() < 2 {
        return None;
    }
    Some(chunks)
}

struct WindowScan {
    boundary: Option<(usize, usize)>,
    lines: usize,
}

fn scan_window(input: &str, begin: usize, end: usize) -> Option<WindowScan> {
    let mut boundary = None;
    let mut pos = begin;
    let mut line_offset = 0usize;
    let mut lines = 0usize;
    while pos < end {
        let (line_end, next) = line_bounds(input, pos);
        let line_end = line_end.min(end);
        let next = next.min(end);
        let line = &input[pos..line_end];
        let line_bytes = line.as_bytes();
        let indent = line_bytes.iter().take_while(|&&b| b == b' ').count();
        let rest = &line[indent..];
        lines += 1;
        if !(rest.is_empty() || rest.bytes().all(|b| b == b' ' || b == b'\t')) {
            if rest.as_bytes()[0] == b'\t' {
                return None;
            }
            if !rest.starts_with('#') {
                if indent == 0 {
                    if rest.starts_with("---")
                        || rest.starts_with("...")
                        || rest.starts_with('%')
                        || rest.starts_with('{')
                        || rest.starts_with('[')
                    {
                        return None;
                    }
                    if (rest.starts_with('?') || rest.starts_with(':'))
                        && (rest.len() == 1 || matches!(rest.as_bytes()[1], b' ' | b'\t' | b'#'))
                    {
                        return None;
                    }
                    boundary = Some((pos, line_offset));
                }
                if line_needs_scan(line, indent) && !line_is_simple(line, indent) {
                    return None;
                }
            }
        }
        pos = next;
        line_offset += 1;
    }
    Some(WindowScan { boundary, lines })
}

const fn danger_table() -> [bool; 256] {
    let mut table = [false; 256];
    let mut i = 0usize;
    let danger = b"\"'{}[]|>!&*";
    while i < danger.len() {
        table[danger[i] as usize] = true;
        i += 1;
    }
    table
}

static DANGER: [bool; 256] = danger_table();

#[inline]
fn line_needs_scan(line: &str, indent: usize) -> bool {
    let bytes = line.as_bytes();
    let mut i = indent;
    while i < bytes.len() {
        if DANGER[bytes[i] as usize] {
            return true;
        }
        i += 1;
    }
    false
}

fn line_is_simple(line: &str, indent: usize) -> bool {
    let bytes = line.as_bytes();
    let mut i = indent;
    let mut prev_space = true;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'#' if prev_space => return true,
            b'"' => {
                i += 1;
                loop {
                    let Some(offset) = memchr::memchr2(b'"', b'\\', &bytes[i..]) else {
                        return false;
                    };
                    let at = i + offset;
                    if bytes[at] == b'\\' {
                        i = at + 2;
                        if i > bytes.len() {
                            return false;
                        }
                        continue;
                    }
                    i = at + 1;
                    break;
                }
                prev_space = false;
            }
            b'\'' => {
                i += 1;
                loop {
                    let Some(offset) = memchr::memchr(b'\'', &bytes[i..]) else {
                        return false;
                    };
                    let at = i + offset;
                    if bytes.get(at + 1) == Some(&b'\'') {
                        i = at + 2;
                        continue;
                    }
                    i = at + 1;
                    break;
                }
                prev_space = false;
            }
            b'{' | b'}' | b'[' | b']' => return false,
            b'|' | b'>' if at_token_start(bytes, i) => return false,
            b'!' | b'&' | b'*'
                if at_token_start(bytes, i)
                    && bytes
                        .get(i + 1)
                        .is_some_and(|next| !next.is_ascii_whitespace()) =>
            {
                return false;
            }
            _ => {
                prev_space = b == b' ' || b == b'\t';
                i += 1;
            }
        }
    }
    true
}

fn at_token_start(bytes: &[u8], index: usize) -> bool {
    index == 0
        || matches!(
            bytes[index - 1],
            b' ' | b'\t' | b':' | b',' | b'[' | b'{' | b'-' | b'?'
        )
}

fn line_bounds(input: &str, start: usize) -> (usize, usize) {
    let bytes = input.as_bytes();
    let Some(offset) = memchr::memchr2(b'\n', b'\r', &bytes[start..]) else {
        return (bytes.len(), bytes.len());
    };
    let i = start + offset;
    if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
        (i, i + 2)
    } else {
        (i, i + 1)
    }
}

#[derive(Clone, Copy)]
struct LineInfo<'a> {
    start: usize,
    end: usize,
    next: usize,
    indent: usize,
    content_start: usize,
    content: &'a str,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScalarStyle {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
    Folded,
}

#[derive(Clone, Debug)]
struct Scalar {
    value: String,
    style: ScalarStyle,
    tag: Option<String>,
}

#[derive(Clone, Debug)]
enum Node {
    Scalar(Scalar),
    Mapping(Vec<(Node, Node)>),
    Sequence(Vec<Node>),
    Pending,
}

impl Node {
    fn empty_scalar(tag: Option<String>) -> Self {
        Node::Scalar(Scalar {
            value: String::new(),
            style: ScalarStyle::Plain,
            tag,
        })
    }
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    line_cache: Cell<Option<LineInfo<'a>>>,
    anchors: HashMap<String, Node>,
    alias_budget: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            pos: 0,
            line_cache: Cell::new(None),
            anchors: HashMap::new(),
            alias_budget: input
                .len()
                .saturating_mul(100)
                .clamp(64 * 1024, MAX_ALIAS_EXPANSION_BYTES),
        }
    }

    fn error(&self, message: impl Into<String>) -> ParseError {
        ParseError::at(message, self.input, self.pos)
    }

    fn error_at(&self, message: impl Into<String>, pos: usize) -> ParseError {
        ParseError::at(message, self.input, pos)
    }

    fn skip_ignorable(&mut self) -> Result<(), ParseError> {
        if let Some(line) = self.line_cache.get()
            && line.start == self.pos
        {
            return Ok(());
        }
        loop {
            if self.pos >= self.input.len() {
                return Ok(());
            }
            let (end, next) = line_bounds(self.input, self.pos);
            let raw = &self.input[self.pos..end];
            let indent = raw.bytes().take_while(|&b| b == b' ').count();
            if raw.as_bytes().get(indent) == Some(&b'\t') {
                if raw.as_bytes()[indent..]
                    .iter()
                    .all(|&b| b == b' ' || b == b'\t')
                {
                    self.pos = next;
                    continue;
                }
                return Err(self.error_at(
                    "found character that cannot start any token",
                    self.pos + indent,
                ));
            }
            let rest = &raw[indent..];
            if rest.is_empty() || rest.starts_with('#') {
                self.pos = next;
                continue;
            }
            self.line_cache.set(Some(LineInfo {
                start: self.pos,
                end,
                next,
                indent,
                content_start: self.pos + indent,
                content: rest,
            }));
            return Ok(());
        }
    }

    fn line_at(&self, start: usize) -> Result<LineInfo<'a>, ParseError> {
        let (end, next) = line_bounds(self.input, start);
        let line = &self.input[start..end];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        if line.as_bytes().get(indent) == Some(&b'\t') {
            return Err(self.error_at(
                "found character that cannot start any token",
                start + indent,
            ));
        }
        let content_start = start + indent;
        Ok(LineInfo {
            start,
            end,
            next,
            indent,
            content_start,
            content: &line[indent..],
        })
    }

    fn current_line(&self) -> Result<LineInfo<'a>, ParseError> {
        if let Some(line) = self.line_cache.get()
            && line.start == self.pos
        {
            return Ok(line);
        }
        let line = self.line_at(self.pos)?;
        self.line_cache.set(Some(line));
        Ok(line)
    }

    fn parse_simple_entries(&mut self) -> Result<Vec<(String, Entry)>, ParseError> {
        let mut entries = Vec::new();
        loop {
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                break;
            }
            let line = self.current_line()?;
            if line.indent != 0 {
                return Err(self.error_at("did not find expected key", line.start));
            }
            if is_seq_item(line.content)
                || line.content.starts_with('{')
                || line.content.starts_with('[')
            {
                return Err(self.error_at("did not find expected key", line.start));
            }
            let line_start = line.start;
            let (key, value_line, value_start) = self.parse_map_key_line(0)?;
            let entry = self.parse_entry_value(&key, 0, value_line, value_start, line_start)?;
            entries.push((key, entry));
        }
        Ok(entries)
    }

    fn parse_document(&mut self) -> Result<BTreeMap<String, Entry>, ParseError> {
        self.skip_ignorable()?;
        let mut saw_marker = false;
        loop {
            if self.pos >= self.input.len() {
                break;
            }
            let line = self.current_line()?;
            if line.indent == 0 && line.content.starts_with('%') {
                if saw_marker {
                    return Err(self.error_at("expected document start", line.start));
                }
                self.pos = line.next;
                self.skip_ignorable()?;
                continue;
            }
            if line.indent == 0 && is_doc_start(line.content) {
                if saw_marker {
                    return Err(self.error(
                        "deserializing from YAML containing more than one document is not \
                         supported",
                    ));
                }
                saw_marker = true;
                let rest = line.content[3..].trim_start_matches([' ', '\t']);
                if !rest.is_empty() && !rest.starts_with('#') {
                    let rest_start = line.content_start + (line.content.len() - rest.len());
                    let root_line = self.line_at(rest_start)?;
                    self.pos = rest_start;
                    self.line_cache.set(Some(root_line));
                    break;
                }
                self.pos = line.next;
                self.skip_ignorable()?;
                continue;
            }
            break;
        }

        let entries = if self.pos >= self.input.len() {
            BTreeMap::new()
        } else {
            let line = self.current_line()?;
            if line.indent == 0 && is_doc_end(line.content) {
                return Err(self.error_at("did not find expected node content", line.start));
            }
            self.parse_root_content(line, 0)?
        };

        self.skip_ignorable()?;
        if self.pos < self.input.len() {
            let line = self.current_line()?;
            if line.indent == 0 && is_doc_end(line.content) {
                let rest = line.content[3..].trim_start_matches([' ', '\t']);
                if !rest.is_empty() && !rest.starts_with('#') {
                    return Err(self.error_at("did not find expected node content", line.start + 3));
                }
                self.pos = line.next;
                self.skip_ignorable()?;
            }
        }
        if self.pos < self.input.len() {
            return Err(self.error(
                "deserializing from YAML containing more than one document is not supported",
            ));
        }
        Ok(entries)
    }

    fn parse_root_content(
        &mut self,
        line: LineInfo<'a>,
        depth: usize,
    ) -> Result<BTreeMap<String, Entry>, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error_at("recursion limit exceeded", line.start));
        }
        // Flow roots, with or without a property prefix, use the flow decoder.
        if line.content.starts_with('{')
            || line.content.starts_with('[')
            || line.content.starts_with('*')
        {
            let node = self.parse_inline_node_line(&line, line.content_start, 0, 1)?;
            return decode_root_map(node);
        }
        if line.content.starts_with('&') || line.content.starts_with('!') {
            let mut current_line = line;
            let mut current_depth = depth;
            loop {
                if current_depth > MAX_DEPTH {
                    return Err(self.error_at("recursion limit exceeded", current_line.start));
                }
                let (_, _, after_props) =
                    self.parse_properties_at(current_line.content_start, &current_line)?;
                let mut cursor = after_props;
                while cursor < current_line.end
                    && matches!(self.input.as_bytes()[cursor], b' ' | b'\t')
                {
                    cursor += 1;
                }
                if cursor >= current_line.end || self.input.as_bytes()[cursor] == b'#' {
                    self.pos = current_line.next;
                    self.skip_ignorable()?;
                    if self.pos >= self.input.len() {
                        return decode_root_map(Node::empty_scalar(None));
                    }
                    let next = self.current_line()?;
                    if next.indent == 0 && is_doc_end(next.content) {
                        return Err(self.error_at("did not find expected node content", next.start));
                    }
                    if next.content.starts_with('&') || next.content.starts_with('!') {
                        current_depth += 1;
                        current_line = next;
                        continue;
                    }
                    return self.parse_root_content(next, current_depth + 1);
                }
                let rest = &self.input[cursor..current_line.end];
                let flow_root = rest.starts_with('{') || rest.starts_with('[');
                if !flow_root
                    && (find_mapping_colon(rest, false).is_some() || is_explicit_key_line(rest))
                {
                    return self.parse_root_block_entries(current_line.indent);
                }
                let rest_line = self.line_at(cursor)?;
                self.pos = cursor;
                self.line_cache.set(Some(rest_line));
                return self.parse_root_content(rest_line, current_depth + 1);
            }
        }
        if line.indent == 0 && is_doc_end(line.content) {
            return Err(self.error_at("did not find expected node content", line.start));
        }
        if find_mapping_colon(line.content, false).is_some() || is_explicit_key_line(line.content) {
            self.parse_root_block_entries(line.indent)
        } else if is_seq_item(line.content) {
            Err(self.error_at("invalid type: sequence, expected a map", line.start))
        } else {
            let node = self.parse_inline_node_line(&line, line.content_start, 0, 1)?;
            decode_root_map(node)
        }
    }

    fn parse_root_block_entries(
        &mut self,
        indent: usize,
    ) -> Result<BTreeMap<String, Entry>, ParseError> {
        let mut entries = BTreeMap::new();
        loop {
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                break;
            }
            let line = self.current_line()?;
            if line.indent < indent {
                break;
            }
            if line.indent == 0 && (is_doc_start(line.content) || is_doc_end(line.content)) {
                break;
            }
            if line.indent > indent {
                return Err(self.error_at("did not find expected key", line.start));
            }
            if is_seq_item(line.content)
                || line.content.starts_with('{')
                || line.content.starts_with('[')
            {
                return Err(self.error_at("did not find expected key", line.start));
            }
            let line_start = line.start;
            let (key, value_line, value_start) = self.parse_map_key_line(indent)?;
            let entry =
                self.parse_entry_value(&key, indent, value_line, value_start, line_start)?;
            entries.insert(key, entry);
        }
        Ok(entries)
    }

    fn parse_entry_value(
        &mut self,
        entry_key: &str,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
        entry_start: usize,
    ) -> Result<Entry, ParseError> {
        let Some(start) = inline_start(self.input, &line, value_start) else {
            self.pos = line.next;
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                return Err(
                    self.error_at(format!("{entry_key}: missing field `version`"), entry_start)
                );
            }
            let next = self.current_line()?;
            if next.indent > parent_indent {
                if next.content.starts_with('{') || next.content.starts_with('[') {
                    let node =
                        self.parse_inline_node_line(&next, next.content_start, parent_indent, 3)?;
                    return decode_entry(node, entry_key);
                }
                if next.content.starts_with('&') || next.content.starts_with('!') {
                    let node =
                        self.parse_node_value(parent_indent, &next, next.content_start, 1)?;
                    return decode_entry(node, entry_key);
                }
                if is_seq_item(next.content) {
                    return Err(self.error_at(
                        "invalid type: sequence, expected struct Entry",
                        next.content_start,
                    ));
                }
                if looks_like_mapping_line(next.content) {
                    return self.parse_entry_fields_block(entry_key, next.indent, next.start);
                }
                let node =
                    self.parse_inline_node_line(&next, next.content_start, parent_indent, 3)?;
                return decode_entry(node, entry_key);
            }
            if next.indent == parent_indent && is_seq_item(next.content) {
                return Err(self.error_at(
                    "invalid type: sequence, expected struct Entry",
                    next.content_start,
                ));
            }
            return Err(self.error_at(format!("{entry_key}: missing field `version`"), entry_start));
        };

        if self.input.as_bytes()[line.content_start] == b':'
            && looks_like_mapping_line(&self.input[start..line.end])
        {
            let mapping_indent = start - line.start;
            let rest = &self.input[start..line.end];
            if rest.starts_with('"') || rest.starts_with('\'') {
                let (key, cursor) = if rest.starts_with('"') {
                    self.parse_double_quoted_to_end(start, &line)?
                } else {
                    self.parse_single_quoted_to_end(start, &line)?
                };
                let mut colon = cursor;
                while colon < line.end && matches!(self.input.as_bytes()[colon], b' ' | b'\t') {
                    colon += 1;
                }
                if colon >= line.end || self.input.as_bytes()[colon] != b':' {
                    return Err(self.error_at("could not find expected ':'", line.start));
                }
                return self.parse_entry_fields_block_with_first(
                    entry_key,
                    mapping_indent,
                    entry_start,
                    Some((key, line, colon + 1)),
                );
            }
            let (colon_rel, _) = find_mapping_colon(rest, false)
                .ok_or_else(|| self.error_at("could not find expected ':'", line.start))?;
            let key = rest[..colon_rel].trim_end_matches([' ', '\t']).to_string();
            if key.is_empty() {
                return Err(self.error_at("did not find expected key", line.start));
            }
            return self.parse_entry_fields_block_with_first(
                entry_key,
                mapping_indent,
                entry_start,
                Some((key, line, start + colon_rel + 1)),
            );
        }
        let byte = self.input.as_bytes()[start];
        match byte {
            b'{' | b'[' | b'&' | b'!' | b'*' => {
                let node = self.parse_node_value(parent_indent, &line, start, 1)?;
                decode_entry(node, entry_key)
            }
            _ => {
                let scalar = self.parse_scalar_value(parent_indent, &line, start, false)?;
                let type_name = scalar_type_name(&scalar);
                Err(self.error_at(
                    format!("{entry_key}: invalid type: {type_name}, expected struct Entry"),
                    start,
                ))
            }
        }
    }

    fn parse_entry_fields_block(
        &mut self,
        entry_key: &str,
        indent: usize,
        entry_start: usize,
    ) -> Result<Entry, ParseError> {
        self.parse_entry_fields_block_with_first(entry_key, indent, entry_start, None)
    }

    fn parse_entry_fields_block_with_first(
        &mut self,
        entry_key: &str,
        indent: usize,
        entry_start: usize,
        first: Option<(String, LineInfo<'a>, usize)>,
    ) -> Result<Entry, ParseError> {
        let mut entry = Entry::default();
        let mut version = None;
        let mut seen = 0u16;
        let mut first = first;
        loop {
            let (field, value_line, value_start) = if let Some(pair) = first.take() {
                pair
            } else {
                self.skip_ignorable()?;
                if self.pos >= self.input.len() {
                    break;
                }
                let line = self.current_line()?;
                if line.indent < indent {
                    break;
                }
                if line.indent > indent {
                    return Err(self.error_at("did not find expected key", line.start));
                }
                if line.indent == 0 && (is_doc_start(line.content) || is_doc_end(line.content)) {
                    break;
                }
                if is_seq_item(line.content) {
                    return Err(self.error_at("did not find expected key", line.start));
                }
                self.parse_map_key_line(indent)?
            };
            let known = match field.as_str() {
                "version" => Some(0),
                "languageName" => Some(1),
                "dependencies" => Some(2),
                "peerDependencies" => Some(3),
                "dependenciesMeta" => Some(4),
                "peerDependenciesMeta" => Some(5),
                "bin" => Some(6),
                "linkType" => Some(7),
                "resolution" => Some(8),
                "checksum" => Some(9),
                "conditions" => Some(10),
                "cacheKey" => Some(11),
                _ => None,
            };
            if let Some(bit) = known {
                let flag = 1u16 << bit;
                if seen & flag != 0 {
                    return Err(self.error_at(
                        format!("{entry_key}: duplicate field `{field}`"),
                        value_line.start,
                    ));
                }
                seen |= flag;
            }
            match field.as_str() {
                "version" => {
                    version = Some(self.parse_string_value(indent, value_line, value_start)?);
                }
                "languageName" => {
                    entry.language_name =
                        self.parse_optional_string_value(indent, value_line, value_start)?;
                }
                "linkType" => {
                    entry.link_type =
                        self.parse_optional_string_value(indent, value_line, value_start)?;
                }
                "resolution" => {
                    entry.resolution =
                        self.parse_optional_string_value(indent, value_line, value_start)?;
                }
                "checksum" => {
                    entry.checksum =
                        self.parse_optional_string_value(indent, value_line, value_start)?;
                }
                "conditions" => {
                    entry.conditions =
                        self.parse_optional_string_value(indent, value_line, value_start)?;
                }
                "cacheKey" => {
                    entry.cache_key =
                        self.parse_optional_string_value(indent, value_line, value_start)?;
                }
                "dependencies" => {
                    entry.dependencies =
                        self.parse_optional_string_map_value(indent, value_line, value_start)?;
                }
                "peerDependencies" => {
                    entry.peer_dependencies =
                        self.parse_optional_string_map_value(indent, value_line, value_start)?;
                }
                "bin" => {
                    entry.bin =
                        self.parse_optional_string_map_value(indent, value_line, value_start)?;
                }
                "dependenciesMeta" => {
                    entry.dependencies_meta =
                        self.parse_optional_meta_map_value(indent, value_line, value_start)?;
                }
                "peerDependenciesMeta" => {
                    entry.peer_dependencies_meta =
                        self.parse_optional_meta_map_value(indent, value_line, value_start)?;
                }
                _ => {
                    self.skip_value_after_key(indent, value_line, value_start, 3)?;
                }
            }
        }
        let Some(version) = version else {
            return Err(self.error_at(format!("{entry_key}: missing field `version`"), entry_start));
        };
        entry.version = version;
        Ok(entry)
    }

    fn parse_map_key_line(
        &mut self,
        indent: usize,
    ) -> Result<(String, LineInfo<'a>, usize), ParseError> {
        let line = self.current_line()?;
        if is_explicit_key_line(line.content) {
            let mut rest_abs = line.content_start + 1;
            while rest_abs < line.end && matches!(self.input.as_bytes()[rest_abs], b' ' | b'\t') {
                rest_abs += 1;
            }
            let key = if rest_abs < line.end && self.input.as_bytes()[rest_abs] != b'#' {
                self.parse_scalar_value(indent, &line, rest_abs, false)?
                    .value
            } else {
                self.pos = line.next;
                self.skip_ignorable()?;
                if self.pos >= self.input.len() {
                    String::new()
                } else {
                    let next = self.current_line()?;
                    if next.indent > indent {
                        let node = self.parse_nested_block_node(indent, false, None, 1)?;
                        decode_string_node(node)?
                    } else {
                        String::new()
                    }
                }
            };
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                return Err(self.error_at("could not find expected ':'", line.start));
            }
            let value_line = self.current_line()?;
            if value_line.indent == indent && is_explicit_value_line(value_line.content) {
                return Ok((key, value_line, value_line.content_start + 1));
            }
            return Err(self.error_at("could not find expected ':'", value_line.start));
        }

        let bytes = self.input.as_bytes();
        let content_start = line.content_start;
        let content = line.content;
        let key_abs;
        let mut key = String::new();
        let mut style = ScalarStyle::Plain;

        if content.starts_with('"') {
            let (value, cursor) = self.parse_double_quoted_to_end(content_start, &line)?;
            if cursor > line.end {
                return Err(self.error_at(
                    "while scanning a simple key, could not find expected ':'",
                    line.start,
                ));
            }
            key.push_str(&value);
            key_abs = cursor;
            style = ScalarStyle::DoubleQuoted;
        } else if content.starts_with('\'') {
            let (value, cursor) = self.parse_single_quoted_to_end(content_start, &line)?;
            if cursor > line.end {
                return Err(self.error_at(
                    "while scanning a simple key, could not find expected ':'",
                    line.start,
                ));
            }
            key.push_str(&value);
            key_abs = cursor;
            style = ScalarStyle::SingleQuoted;
        } else if content.starts_with('*') {
            let start = content_start + 1;
            let mut cursor = start;
            while cursor < line.end
                && !matches!(
                    bytes[cursor],
                    b' ' | b'\t' | b':' | b',' | b'[' | b']' | b'{' | b'}'
                )
            {
                cursor += 1;
            }
            let name = &self.input[start..cursor];
            key = self.lookup_alias(name, line.start)?;
            key_abs = cursor;
        } else if content.starts_with('&') || content.starts_with('!') {
            let (anchor, tag, after_props) = self.parse_properties_at(content_start, &line)?;
            let mut cursor = after_props;
            while cursor < line.end && matches!(bytes[cursor], b' ' | b'\t') {
                cursor += 1;
            }
            if cursor >= line.end || bytes[cursor] == b'#' {
                return Err(self.error_at("did not find expected key", line.start));
            }
            let (value, cursor, value_style) = self.parse_key_scalar_at(cursor, &line, indent)?;
            key = value;
            key_abs = cursor;
            style = value_style;
            if let Some(anchor) = anchor {
                let node = Node::Scalar(Scalar {
                    value: key.clone(),
                    style,
                    tag,
                });
                Node::charge_budget(&mut self.alias_budget, node.allocation_bytes())?;
                self.anchors.insert(anchor.to_string(), node);
            }
        } else {
            if content.starts_with('-')
                && (content.len() == 1 || matches!(content.as_bytes()[1], b' ' | b'\t'))
            {
                return Err(self.error_at("did not find expected key", line.start));
            }
            if (content.starts_with('?') || content.starts_with(':'))
                && (content == "?"
                    || content == ":"
                    || matches!(content.as_bytes().get(1), Some(b' ' | b'\t')))
            {
                return Err(self.error_at("did not find expected key", line.start));
            }
            let colon_rel = if content.as_bytes().contains(&b'#')
                || content.as_bytes().contains(&b'"')
                || content.as_bytes().contains(&b'\'')
            {
                find_mapping_colon(content, false)
                    .ok_or_else(|| self.error_at("could not find expected ':'", line.start))?
                    .0
            } else {
                find_plain_colon(content)
                    .ok_or_else(|| self.error_at("could not find expected ':'", line.start))?
            };
            let raw_key = content[..colon_rel].trim_end_matches([' ', '\t']);
            if raw_key.is_empty() {
                return Err(self.error_at("did not find expected key", line.start));
            }
            validate_plain_scalar_start(raw_key, &self.input[content_start..])?;
            key = raw_key.to_string();
            key_abs = content_start + colon_rel;
        }

        let mut colon = key_abs;
        while colon < line.end && matches!(bytes[colon], b' ' | b'\t') {
            colon += 1;
        }
        if colon >= line.end || bytes[colon] != b':' {
            return Err(self.error_at("could not find expected ':'", line.start));
        }
        if colon + 1 < line.end && !matches!(bytes[colon + 1], b' ' | b'\t' | b'#') {
            return Err(self.error_at("could not find expected ':'", line.start));
        }
        if style == ScalarStyle::Plain && key.is_empty() {
            return Err(self.error_at("did not find expected key", line.start));
        }
        Ok((key, line, colon + 1))
    }

    fn parse_key_scalar_at(
        &mut self,
        start: usize,
        line: &LineInfo<'a>,
        _parent_indent: usize,
    ) -> Result<(String, usize, ScalarStyle), ParseError> {
        let byte = self.input.as_bytes()[start];
        match byte {
            b'"' => {
                let (value, cursor) = self.parse_double_quoted_to_end(start, line)?;
                if cursor > line.end {
                    return Err(self.error_at("could not find expected ':'", start));
                }
                Ok((value, cursor, ScalarStyle::DoubleQuoted))
            }
            b'\'' => {
                let (value, cursor) = self.parse_single_quoted_to_end(start, line)?;
                if cursor > line.end {
                    return Err(self.error_at("could not find expected ':'", start));
                }
                Ok((value, cursor, ScalarStyle::SingleQuoted))
            }
            b'*' => {
                let mut cursor = start + 1;
                while cursor < line.end
                    && !matches!(
                        self.input.as_bytes()[cursor],
                        b' ' | b'\t' | b':' | b',' | b'[' | b']' | b'{' | b'}'
                    )
                {
                    cursor += 1;
                }
                let name = &self.input[start + 1..cursor];
                let value = self.lookup_alias(name, start)?;
                Ok((value, cursor, ScalarStyle::Plain))
            }
            b'{' | b'[' => {
                let mut cursor = start;
                let node = self.parse_flow_node(&mut cursor, 1)?;
                let value = decode_string_node(node)?;
                Ok((value, cursor, ScalarStyle::Plain))
            }
            _ => {
                let rest = &self.input[start..line.end];
                let (colon_rel, _) = find_mapping_colon(rest, false)
                    .ok_or_else(|| self.error_at("could not find expected ':'", start))?;
                let raw = rest[..colon_rel].trim_end_matches([' ', '\t']);
                validate_plain_scalar_start(raw, rest)?;
                Ok((raw.to_string(), start + colon_rel, ScalarStyle::Plain))
            }
        }
    }

    fn parse_string_value(
        &mut self,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
    ) -> Result<String, ParseError> {
        let Some(start) = inline_start(self.input, &line, value_start) else {
            self.pos = line.next;
            let node = self.parse_nested_block_node(parent_indent, true, None, 1)?;
            return decode_string_node(node);
        };
        let byte = self.input.as_bytes()[start];
        match byte {
            b'&' | b'!' | b'*' | b'{' | b'[' => {
                let node = self.parse_node_value(parent_indent, &line, start, 1)?;
                decode_string_node(node)
            }
            b'|' | b'>' => {
                let (value, _style) = self.parse_block_scalar(start, &line, parent_indent)?;
                Ok(value)
            }
            _ => {
                let scalar = self.parse_scalar_value(parent_indent, &line, start, false)?;
                Ok(scalar.value)
            }
        }
    }

    fn parse_optional_string_value(
        &mut self,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
    ) -> Result<Option<String>, ParseError> {
        let Some(start) = inline_start(self.input, &line, value_start) else {
            self.pos = line.next;
            let node = self.parse_nested_block_node(parent_indent, true, None, 1)?;
            return decode_option_string_node(node);
        };
        let byte = self.input.as_bytes()[start];
        match byte {
            b'&' | b'!' | b'*' | b'{' | b'[' => {
                let node = self.parse_node_value(parent_indent, &line, start, 1)?;
                decode_option_string_node(node)
            }
            b'|' | b'>' => {
                let (value, _style) = self.parse_block_scalar(start, &line, parent_indent)?;
                Ok(Some(value))
            }
            b'\'' | b'"' => {
                let scalar = self.parse_scalar_value(parent_indent, &line, start, true)?;
                Ok(Some(scalar.value))
            }
            _ => {
                let scalar = self.parse_scalar_value(parent_indent, &line, start, true)?;
                if is_plain_null(&scalar.value, ScalarStyle::Plain) {
                    Ok(None)
                } else {
                    Ok(Some(scalar.value))
                }
            }
        }
    }

    fn parse_optional_string_map_value(
        &mut self,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
    ) -> Result<Option<BTreeMap<String, String>>, ParseError> {
        let Some(start) = inline_start(self.input, &line, value_start) else {
            self.pos = line.next;
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                return Ok(None);
            }
            let next = self.current_line()?;
            if next.indent > parent_indent {
                if next.content.starts_with('{') || next.content.starts_with('[') {
                    let node =
                        self.parse_inline_node_line(&next, next.content_start, parent_indent, 3)?;
                    return decode_option_string_map_node(node);
                }
                if next.content.starts_with('&')
                    || next.content.starts_with('!')
                    || next.content.starts_with('*')
                {
                    let node =
                        self.parse_node_value(parent_indent, &next, next.content_start, 1)?;
                    return decode_option_string_map_node(node);
                }
                if is_seq_item(next.content) {
                    return Err(
                        self.error_at("invalid type: sequence, expected a map", next.content_start)
                    );
                }
                if looks_like_mapping_line(next.content) {
                    return self.parse_string_map_block(next.indent).map(Some);
                }
                let node =
                    self.parse_inline_node_line(&next, next.content_start, parent_indent, 3)?;
                return decode_option_string_map_node(node);
            }
            if next.indent == parent_indent && is_seq_item(next.content) {
                return Err(
                    self.error_at("invalid type: sequence, expected a map", next.content_start)
                );
            }
            return Ok(None);
        };
        let byte = self.input.as_bytes()[start];
        match byte {
            b'&' | b'!' | b'*' | b'{' | b'[' => {
                let node = self.parse_node_value(parent_indent, &line, start, 1)?;
                decode_option_string_map_node(node)
            }
            b'\'' | b'"' | b'|' | b'>' => {
                Err(self.error_at("invalid type: string, expected a map", start))
            }
            _ => {
                let (value, end) = plain_line_value_with_end(self.input, &line, start)?;
                if is_plain_null(&value, ScalarStyle::Plain) {
                    self.finish_line_with(end, &line)?;
                    Ok(None)
                } else {
                    Err(self.error_at("invalid type: string, expected a map", start))
                }
            }
        }
    }

    fn parse_optional_meta_map_value(
        &mut self,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
    ) -> Result<Option<BTreeMap<String, DependencyMeta>>, ParseError> {
        let Some(start) = inline_start(self.input, &line, value_start) else {
            self.pos = line.next;
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                return Ok(None);
            }
            let next = self.current_line()?;
            if next.indent > parent_indent {
                if next.content.starts_with('{') || next.content.starts_with('[') {
                    let node =
                        self.parse_inline_node_line(&next, next.content_start, parent_indent, 3)?;
                    return decode_option_meta_map_node(node);
                }
                if next.content.starts_with('&')
                    || next.content.starts_with('!')
                    || next.content.starts_with('*')
                {
                    let node =
                        self.parse_node_value(parent_indent, &next, next.content_start, 1)?;
                    return decode_option_meta_map_node(node);
                }
                if is_seq_item(next.content) {
                    return Err(
                        self.error_at("invalid type: sequence, expected a map", next.content_start)
                    );
                }
                if looks_like_mapping_line(next.content) {
                    return self.parse_meta_map_block(next.indent).map(Some);
                }
                let node =
                    self.parse_inline_node_line(&next, next.content_start, parent_indent, 3)?;
                return decode_option_meta_map_node(node);
            }
            if next.indent == parent_indent && is_seq_item(next.content) {
                return Err(
                    self.error_at("invalid type: sequence, expected a map", next.content_start)
                );
            }
            return Ok(None);
        };
        let byte = self.input.as_bytes()[start];
        match byte {
            b'&' | b'!' | b'*' | b'{' | b'[' => {
                let node = self.parse_node_value(parent_indent, &line, start, 1)?;
                decode_option_meta_map_node(node)
            }
            b'\'' | b'"' | b'|' | b'>' => {
                Err(self.error_at("invalid type: string, expected a map", start))
            }
            _ => {
                let (value, end) = plain_line_value_with_end(self.input, &line, start)?;
                if is_plain_null(&value, ScalarStyle::Plain) {
                    self.finish_line_with(end, &line)?;
                    Ok(None)
                } else {
                    Err(self.error_at("invalid type: string, expected a map", start))
                }
            }
        }
    }

    fn parse_string_map_block(
        &mut self,
        indent: usize,
    ) -> Result<BTreeMap<String, String>, ParseError> {
        let mut map = BTreeMap::new();
        loop {
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                break;
            }
            let line = self.current_line()?;
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(self.error_at("did not find expected key", line.start));
            }
            if is_seq_item(line.content) {
                return Err(self.error_at("did not find expected key", line.start));
            }
            let (key, value_line, value_start) = self.parse_map_key_line(indent)?;
            let value = self.parse_string_value(indent, value_line, value_start)?;
            map.insert(key, value);
        }
        Ok(map)
    }

    fn parse_meta_map_block(
        &mut self,
        indent: usize,
    ) -> Result<BTreeMap<String, DependencyMeta>, ParseError> {
        let mut map = BTreeMap::new();
        loop {
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                break;
            }
            let line = self.current_line()?;
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(self.error_at("did not find expected key", line.start));
            }
            if is_seq_item(line.content) {
                return Err(self.error_at("did not find expected key", line.start));
            }
            let (key, value_line, value_start) = self.parse_map_key_line(indent)?;
            let meta = self.parse_meta_struct_value(indent, value_line, value_start)?;
            map.insert(key, meta);
        }
        Ok(map)
    }

    fn parse_meta_struct_value(
        &mut self,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
    ) -> Result<DependencyMeta, ParseError> {
        let Some(start) = inline_start(self.input, &line, value_start) else {
            self.pos = line.next;
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                return Ok(DependencyMeta::default());
            }
            let next = self.current_line()?;
            if next.indent > parent_indent {
                if next.content.starts_with('{') || next.content.starts_with('[') {
                    let node =
                        self.parse_inline_node_line(&next, next.content_start, parent_indent, 3)?;
                    return decode_meta_node(node);
                }
                if next.content.starts_with('&')
                    || next.content.starts_with('!')
                    || next.content.starts_with('*')
                {
                    let node =
                        self.parse_node_value(parent_indent, &next, next.content_start, 1)?;
                    return decode_meta_node(node);
                }
                if is_seq_item(next.content) {
                    return Err(self.error_at(
                        "invalid type: sequence, expected struct DependencyMeta",
                        next.content_start,
                    ));
                }
                if looks_like_mapping_line(next.content) {
                    return self.parse_meta_fields_block(next.indent);
                }
                return Err(self.error_at(
                    "invalid type: string, expected struct DependencyMeta",
                    next.content_start,
                ));
            }
            return Ok(DependencyMeta::default());
        };
        let byte = self.input.as_bytes()[start];
        match byte {
            b'&' | b'!' | b'*' | b'{' | b'[' => {
                let node = self.parse_node_value(parent_indent, &line, start, 1)?;
                decode_meta_node(node)
            }
            _ => Err(self.error_at(
                "invalid type: string, expected struct DependencyMeta",
                start,
            )),
        }
    }

    fn parse_meta_fields_block(&mut self, indent: usize) -> Result<DependencyMeta, ParseError> {
        let mut meta = DependencyMeta::default();
        let mut seen = 0u8;
        loop {
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                break;
            }
            let line = self.current_line()?;
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(self.error_at("did not find expected key", line.start));
            }
            if is_seq_item(line.content) {
                return Err(self.error_at("did not find expected key", line.start));
            }
            let (field, value_line, value_start) = self.parse_map_key_line(indent)?;
            let known = match field.as_str() {
                "optional" => Some(0),
                "unplugged" => Some(1),
                "built" => Some(2),
                _ => None,
            };
            if let Some(bit) = known {
                let flag = 1u8 << bit;
                if seen & flag != 0 {
                    return Err(
                        self.error_at(format!("duplicate field `{field}`"), value_line.start)
                    );
                }
                seen |= flag;
            }
            match field.as_str() {
                "optional" => {
                    meta.optional =
                        self.parse_optional_bool_value(indent, value_line, value_start)?;
                }
                "unplugged" => {
                    meta.unplugged =
                        self.parse_optional_bool_value(indent, value_line, value_start)?;
                }
                "built" => {
                    meta.built = self.parse_optional_bool_value(indent, value_line, value_start)?;
                }
                _ => {
                    self.skip_value_after_key(indent, value_line, value_start, 3)?;
                }
            }
        }
        Ok(meta)
    }

    fn parse_optional_bool_value(
        &mut self,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
    ) -> Result<Option<bool>, ParseError> {
        let Some(start) = inline_start(self.input, &line, value_start) else {
            self.pos = line.next;
            let node = self.parse_nested_block_node(parent_indent, true, None, 1)?;
            return decode_option_bool_node(node);
        };
        let byte = self.input.as_bytes()[start];
        match byte {
            b'\'' | b'"' => Err(self.error_at("invalid type: string, expected a boolean", start)),
            b'&' | b'!' | b'*' | b'{' | b'[' | b'|' | b'>' => {
                let node = self.parse_node_value(parent_indent, &line, start, 1)?;
                decode_option_bool_node(node)
            }
            _ => {
                let (value, end) = plain_line_value_with_end(self.input, &line, start)?;
                self.finish_line_with(end, &line)?;
                if is_plain_null(&value, ScalarStyle::Plain) {
                    return Ok(None);
                }
                match value.as_str() {
                    "true" | "True" | "TRUE" => Ok(Some(true)),
                    "false" | "False" | "FALSE" => Ok(Some(false)),
                    _ => Err(self.error_at(
                        format!("invalid type: string \"{value}\", expected a boolean"),
                        start,
                    )),
                }
            }
        }
    }

    fn skip_value_after_key(
        &mut self,
        parent_indent: usize,
        line: LineInfo<'a>,
        value_start: usize,
        depth: usize,
    ) -> Result<(), ParseError> {
        let _ = self.parse_node_value(parent_indent, &line, value_start, depth)?;
        Ok(())
    }

    fn parse_node_value(
        &mut self,
        parent_indent: usize,
        line: &LineInfo<'a>,
        value_start: usize,
        depth: usize,
    ) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error_at("recursion limit exceeded", line.start));
        }
        let Some(start) = inline_start(self.input, line, value_start) else {
            self.pos = line.next;
            return self.parse_nested_block_node(parent_indent, true, None, depth);
        };
        let (anchor, tag, after_props) = self.parse_properties_at(start, line)?;
        let mut cursor = after_props;
        while cursor < line.end && matches!(self.input.as_bytes()[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if cursor >= line.end || self.input.as_bytes()[cursor] == b'#' {
            self.pos = line.next;
            let pending_anchor = anchor;
            if let Some(name) = pending_anchor {
                self.anchors.insert(name.to_string(), Node::Pending);
            }
            let mut node = self.parse_nested_block_node(parent_indent, true, tag.clone(), depth)?;
            if let Some(name) = pending_anchor {
                return attach_anchor_node(
                    &mut node,
                    tag,
                    name,
                    &mut self.anchors,
                    &mut self.alias_budget,
                    depth,
                );
            }
            if let Some(tag) = tag {
                apply_tag(&mut node, tag);
            }
            return Ok(node);
        }
        if line.content.starts_with(':')
            && self.input.as_bytes()[line.content_start] == b':'
            && looks_like_mapping_line(&self.input[cursor..line.end])
        {
            let mapping_indent = cursor - line.start;
            let (key, value_start) =
                self.parse_generic_key_at(line, cursor, mapping_indent, depth)?;
            return self
                .parse_block_mapping_node_with_first(
                    mapping_indent,
                    depth + 1,
                    Some((key, *line, value_start)),
                )
                .map(|node| {
                    if let Some(tag) = tag {
                        let mut node = node;
                        apply_tag(&mut node, tag);
                        node
                    } else {
                        node
                    }
                });
        }
        let node =
            self.parse_inline_node_at(&mut cursor, line, parent_indent, depth, tag.clone())?;
        self.register_anchor(anchor, tag, node, depth)
    }

    fn parse_inline_node_line(
        &mut self,
        line: &LineInfo<'a>,
        start: usize,
        parent_indent: usize,
        depth: usize,
    ) -> Result<Node, ParseError> {
        let (anchor, tag, after_props) = self.parse_properties_at(start, line)?;
        let mut cursor = after_props;
        while cursor < line.end && matches!(self.input.as_bytes()[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if cursor >= line.end || self.input.as_bytes()[cursor] == b'#' {
            self.pos = line.next;
            if let Some(name) = anchor {
                self.anchors.insert(name.to_string(), Node::Pending);
            }
            let mut node =
                self.parse_nested_block_node(line.indent, true, tag.clone(), depth + 1)?;
            if let Some(name) = anchor {
                return attach_anchor_node(
                    &mut node,
                    tag,
                    name,
                    &mut self.anchors,
                    &mut self.alias_budget,
                    depth + 1,
                );
            }
            if let Some(tag) = tag {
                apply_tag(&mut node, tag);
            }
            return Ok(node);
        }
        let node =
            self.parse_inline_node_at(&mut cursor, line, parent_indent, depth + 1, tag.clone())?;
        self.register_anchor(anchor, tag, node, depth + 1)
    }

    fn parse_inline_node_at(
        &mut self,
        cursor: &mut usize,
        line: &LineInfo<'a>,
        parent_indent: usize,
        depth: usize,
        tag: Option<String>,
    ) -> Result<Node, ParseError> {
        let byte = self.input.as_bytes()[*cursor];
        match byte {
            b'*' => {
                let start = *cursor + 1;
                let mut end = start;
                while end < self.input.len()
                    && !matches!(
                        self.input.as_bytes()[end],
                        b' ' | b'\t' | b'\r' | b'\n' | b',' | b'[' | b']' | b'{' | b'}' | b'#'
                    )
                {
                    end += 1;
                }
                let name = &self.input[start..end];
                let mut node = self.lookup_alias_node(name, *cursor, depth)?;
                if let Some(tag) = tag {
                    apply_tag(&mut node, tag);
                }
                self.finish_line_at(end)?;
                *cursor = end;
                Ok(node)
            }
            b'\'' => {
                let (value, end) = self.parse_single_quoted_to_end(*cursor, line)?;
                let node = Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::SingleQuoted,
                    tag,
                });
                if end <= line.end {
                    self.finish_line_with(end, line)?;
                } else {
                    self.finish_line_at(end)?;
                }
                *cursor = end;
                Ok(node)
            }
            b'"' => {
                let (value, end) = self.parse_double_quoted_to_end(*cursor, line)?;
                let node = Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::DoubleQuoted,
                    tag,
                });
                if end <= line.end {
                    self.finish_line_with(end, line)?;
                } else {
                    self.finish_line_at(end)?;
                }
                *cursor = end;
                Ok(node)
            }
            b'{' | b'[' => {
                let node = self.parse_flow_node(cursor, depth + 1)?;
                let mut node = node;
                if let Some(tag) = tag {
                    apply_tag(&mut node, tag);
                }
                self.finish_line_at(*cursor)?;
                Ok(node)
            }
            b'|' | b'>' => {
                let (value, style) =
                    self.parse_block_scalar_with_line(*cursor, line, parent_indent)?;
                *cursor = self.pos;
                Ok(Node::Scalar(Scalar { value, style, tag }))
            }
            _ => {
                let value = self.parse_plain_scalar_line(*cursor, line, parent_indent)?;
                *cursor = self.pos;
                Ok(Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::Plain,
                    tag,
                }))
            }
        }
    }

    fn register_anchor(
        &mut self,
        anchor: Option<&str>,
        tag: Option<String>,
        mut node: Node,
        depth: usize,
    ) -> Result<Node, ParseError> {
        if let Some(tag) = tag {
            apply_tag(&mut node, tag);
        }
        if let Some(name) = anchor {
            if matches!(node, Node::Pending) {
                return Err(self.error("recursive alias"));
            }
            let stored = node.clone_with_budget(&mut self.alias_budget, depth)?;
            self.anchors.insert(name.to_string(), stored);
        }
        Ok(node)
    }

    fn parse_scalar_value(
        &mut self,
        parent_indent: usize,
        line: &LineInfo<'a>,
        start: usize,
        _optional: bool,
    ) -> Result<Scalar, ParseError> {
        let byte = self.input.as_bytes()[start];
        match byte {
            b'\'' => {
                let (value, end) = self.parse_single_quoted_to_end(start, line)?;
                if end <= line.end {
                    self.finish_line_with(end, line)?;
                } else {
                    self.finish_line_at(end)?;
                }
                Ok(Scalar {
                    value,
                    style: ScalarStyle::SingleQuoted,
                    tag: None,
                })
            }
            b'"' => {
                let (value, end) = self.parse_double_quoted_to_end(start, line)?;
                if end <= line.end {
                    self.finish_line_with(end, line)?;
                } else {
                    self.finish_line_at(end)?;
                }
                Ok(Scalar {
                    value,
                    style: ScalarStyle::DoubleQuoted,
                    tag: None,
                })
            }
            b'|' | b'>' => {
                let (value, style) =
                    self.parse_block_scalar_with_line(start, line, parent_indent)?;
                Ok(Scalar {
                    value,
                    style,
                    tag: None,
                })
            }
            _ => {
                let value = self.parse_plain_scalar_line(start, line, parent_indent)?;
                Ok(Scalar {
                    value,
                    style: ScalarStyle::Plain,
                    tag: None,
                })
            }
        }
    }

    fn parse_properties_at(
        &self,
        start: usize,
        line: &LineInfo<'a>,
    ) -> Result<(Option<&'a str>, Option<String>, usize), ParseError> {
        let bytes = self.input.as_bytes();
        let mut cursor = start;
        let mut anchor: Option<&'a str> = None;
        let mut tag: Option<String> = None;
        loop {
            while cursor < line.end && matches!(bytes[cursor], b' ' | b'\t') {
                cursor += 1;
            }
            if cursor >= line.end {
                break;
            }
            match bytes[cursor] {
                b'&' => {
                    if anchor.is_some() {
                        return Err(self.error_at("duplicate anchor", cursor));
                    }
                    let name_start = cursor + 1;
                    let mut name_end = name_start;
                    while name_end < line.end
                        && !matches!(
                            bytes[name_end],
                            b' ' | b'\t' | b',' | b'[' | b']' | b'{' | b'}'
                        )
                    {
                        name_end += 1;
                    }
                    if name_end == name_start {
                        return Err(self.error_at("did not find expected anchor name", cursor));
                    }
                    anchor = Some(&self.input[name_start..name_end]);
                    cursor = name_end;
                }
                b'!' => {
                    let tag_start = cursor;
                    let mut end = cursor + 1;
                    if bytes.get(end) == Some(&b'<') {
                        end += 1;
                        while end < line.end && bytes[end] != b'>' {
                            end += 1;
                        }
                        if end >= line.end {
                            return Err(self.error_at("unclosed tag", tag_start));
                        }
                        end += 1;
                    } else {
                        while end < line.end
                            && !matches!(
                                bytes[end],
                                b' ' | b'\t' | b',' | b'[' | b']' | b'{' | b'}'
                            )
                        {
                            end += 1;
                        }
                    }
                    tag = Some(self.input[tag_start..end].to_string());
                    cursor = end;
                }
                _ => break,
            }
        }
        Ok((anchor, tag, cursor))
    }

    fn parse_nested_block_node(
        &mut self,
        parent_indent: usize,
        allow_indentless_seq: bool,
        tag: Option<String>,
        depth: usize,
    ) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error("recursion limit exceeded"));
        }
        self.skip_ignorable()?;
        if self.pos >= self.input.len() {
            return Ok(Node::empty_scalar(tag));
        }
        let line = self.current_line()?;
        if line.indent > parent_indent {
            let mut node = if is_seq_item(line.content) {
                self.parse_block_sequence(line.indent, depth)?
            } else if looks_like_mapping_line(line.content) {
                self.parse_block_mapping_node(line.indent, depth)?
            } else {
                self.parse_inline_node_line(&line, line.content_start, parent_indent, depth)?
            };
            if let Some(tag) = tag {
                apply_tag(&mut node, tag);
            }
            return Ok(node);
        }
        if allow_indentless_seq && line.indent == parent_indent && is_seq_item(line.content) {
            let mut node = self.parse_block_sequence(line.indent, depth)?;
            if let Some(tag) = tag {
                apply_tag(&mut node, tag);
            }
            return Ok(node);
        }
        Ok(Node::empty_scalar(tag))
    }

    fn parse_block_mapping_node(
        &mut self,
        indent: usize,
        depth: usize,
    ) -> Result<Node, ParseError> {
        self.parse_block_mapping_node_with_first(indent, depth, None)
    }

    fn parse_block_mapping_node_with_first(
        &mut self,
        indent: usize,
        depth: usize,
        first: Option<(Node, LineInfo<'a>, usize)>,
    ) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error("recursion limit exceeded"));
        }
        let mut mapping = Vec::new();
        let mut first = first;
        loop {
            let (key, value_line, value_start) = if let Some(pair) = first.take() {
                pair
            } else {
                self.skip_ignorable()?;
                if self.pos >= self.input.len() {
                    break;
                }
                let line = self.current_line()?;
                if line.indent < indent {
                    break;
                }
                if line.indent == 0 && (is_doc_start(line.content) || is_doc_end(line.content)) {
                    break;
                }
                if line.indent > indent {
                    return Err(self.error_at("did not find expected key", line.start));
                }
                if is_seq_item(line.content) {
                    break;
                }
                self.parse_generic_key_line(indent, depth)?
            };
            let value = self.parse_node_value(indent, &value_line, value_start, depth + 1)?;
            mapping.push((key, value));
        }
        Ok(Node::Mapping(mapping))
    }

    fn parse_generic_key_at(
        &mut self,
        line: &LineInfo<'a>,
        content_start: usize,
        indent: usize,
        depth: usize,
    ) -> Result<(Node, usize), ParseError> {
        let bytes = self.input.as_bytes();
        let (anchor, tag, after_props) = self.parse_properties_at(content_start, line)?;
        let mut cursor = after_props;
        while cursor < line.end && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if cursor >= line.end || bytes[cursor] == b'#' {
            return Err(self.error_at("did not find expected key", line.start));
        }
        let key_node = match bytes[cursor] {
            b'"' => {
                let (value, end) = self.parse_double_quoted_to_end(cursor, line)?;
                cursor = end;
                Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::DoubleQuoted,
                    tag: tag.clone(),
                })
            }
            b'\'' => {
                let (value, end) = self.parse_single_quoted_to_end(cursor, line)?;
                cursor = end;
                Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::SingleQuoted,
                    tag: tag.clone(),
                })
            }
            b'{' | b'[' => self.parse_flow_node(&mut cursor, depth + 1)?,
            b'*' => {
                let start = cursor + 1;
                let mut end = start;
                while end < line.end
                    && !matches!(
                        bytes[end],
                        b' ' | b'\t' | b':' | b',' | b'[' | b']' | b'{' | b'}'
                    )
                {
                    end += 1;
                }
                let name = &self.input[start..end];
                cursor = end;
                self.lookup_alias_node(name, start, depth)?
            }
            _ => {
                let rest = &self.input[cursor..line.end];
                let (colon_rel, _) = find_mapping_colon(rest, false)
                    .ok_or_else(|| self.error_at("could not find expected ':'", line.start))?;
                let raw = rest[..colon_rel].trim_end_matches([' ', '\t']);
                if raw.is_empty() {
                    return Err(self.error_at("did not find expected key", line.start));
                }
                validate_plain_scalar_start(raw, rest)?;
                let node = Node::Scalar(Scalar {
                    value: raw.to_string(),
                    style: ScalarStyle::Plain,
                    tag: tag.clone(),
                });
                cursor += colon_rel;
                node
            }
        };
        let mut colon = cursor;
        while colon < line.end && matches!(bytes[colon], b' ' | b'\t') {
            colon += 1;
        }
        if colon >= line.end || bytes[colon] != b':' {
            return Err(self.error_at("could not find expected ':'", line.start));
        }
        if colon + 1 < line.end && !matches!(bytes[colon + 1], b' ' | b'\t' | b'#') {
            return Err(self.error_at("could not find expected ':'", line.start));
        }
        let key_node = if let Some(anchor) = anchor {
            let stored = key_node.clone_with_budget(&mut self.alias_budget, depth)?;
            self.anchors.insert(anchor.to_string(), stored);
            key_node
        } else {
            key_node
        };
        let _ = indent;
        Ok((key_node, colon + 1))
    }

    fn parse_generic_key_line(
        &mut self,
        indent: usize,
        depth: usize,
    ) -> Result<(Node, LineInfo<'a>, usize), ParseError> {
        let line = self.current_line()?;
        if is_explicit_key_line(line.content) {
            let mut rest = line.content_start + 1;
            while rest < line.end && matches!(self.input.as_bytes()[rest], b' ' | b'\t') {
                rest += 1;
            }
            let key = if rest < line.end && self.input.as_bytes()[rest] != b'#' {
                self.parse_inline_node_line(&line, rest, indent, depth + 1)?
            } else {
                self.pos = line.next;
                self.parse_nested_block_node(indent, false, None, depth + 1)?
            };
            self.skip_ignorable()?;
            if self.pos >= self.input.len() {
                return Err(self.error_at("could not find expected ':'", line.start));
            }
            let value_line = self.current_line()?;
            if value_line.indent == indent && is_explicit_value_line(value_line.content) {
                return Ok((key, value_line, value_line.content_start + 1));
            }
            return Err(self.error_at("could not find expected ':'", value_line.start));
        }

        let bytes = self.input.as_bytes();
        let (anchor, tag, after_props) = self.parse_properties_at(line.content_start, &line)?;
        let mut cursor = after_props;
        while cursor < line.end && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
        if cursor >= line.end || bytes[cursor] == b'#' {
            return Err(self.error_at("did not find expected key", line.start));
        }
        let key_node = match bytes[cursor] {
            b'"' => {
                let (value, end) = self.parse_double_quoted_to_end(cursor, &line)?;
                cursor = end;
                Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::DoubleQuoted,
                    tag: tag.clone(),
                })
            }
            b'\'' => {
                let (value, end) = self.parse_single_quoted_to_end(cursor, &line)?;
                cursor = end;
                Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::SingleQuoted,
                    tag: tag.clone(),
                })
            }
            b'{' | b'[' => self.parse_flow_node(&mut cursor, depth + 1)?,
            b'*' => {
                let start = cursor + 1;
                let mut end = start;
                while end < line.end
                    && !matches!(
                        bytes[end],
                        b' ' | b'\t' | b':' | b',' | b'[' | b']' | b'{' | b'}'
                    )
                {
                    end += 1;
                }
                let name = &self.input[start..end];
                cursor = end;
                self.lookup_alias_node(name, start, depth)?
            }
            _ => {
                let rest = &self.input[cursor..line.end];
                let (colon_rel, _) = find_mapping_colon(rest, false)
                    .ok_or_else(|| self.error_at("could not find expected ':'", line.start))?;
                let raw = rest[..colon_rel].trim_end_matches([' ', '\t']);
                if raw.is_empty() {
                    return Err(self.error_at("did not find expected key", line.start));
                }
                validate_plain_scalar_start(raw, rest)?;
                let node = Node::Scalar(Scalar {
                    value: raw.to_string(),
                    style: ScalarStyle::Plain,
                    tag: tag.clone(),
                });
                cursor += colon_rel;
                node
            }
        };
        let mut colon = cursor;
        while colon < line.end && matches!(bytes[colon], b' ' | b'\t') {
            colon += 1;
        }
        if colon >= line.end || bytes[colon] != b':' {
            return Err(self.error_at("could not find expected ':'", line.start));
        }
        if colon + 1 < line.end && !matches!(bytes[colon + 1], b' ' | b'\t' | b'#') {
            return Err(self.error_at("could not find expected ':'", line.start));
        }
        let key_node = if let Some(anchor) = anchor {
            let stored = key_node.clone_with_budget(&mut self.alias_budget, depth)?;
            self.anchors.insert(anchor.to_string(), stored);
            key_node
        } else {
            key_node
        };
        Ok((key_node, line, colon + 1))
    }

    fn parse_block_sequence(&mut self, indent: usize, depth: usize) -> Result<Node, ParseError> {
        self.parse_block_sequence_with_first(indent, depth, None)
    }

    fn parse_block_sequence_with_first(
        &mut self,
        indent: usize,
        depth: usize,
        first: Option<(LineInfo<'a>, usize)>,
    ) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error("recursion limit exceeded"));
        }
        let mut items = Vec::new();
        let mut first = first;
        loop {
            let (line, dash) = if let Some(pair) = first.take() {
                pair
            } else {
                self.skip_ignorable()?;
                if self.pos >= self.input.len() {
                    break;
                }
                let line = self.current_line()?;
                if line.indent < indent {
                    break;
                }
                if line.indent > indent {
                    return Err(self.error_at("did not find expected key", line.start));
                }
                if !is_seq_item(line.content) {
                    break;
                }
                (line, line.content_start)
            };
            let mut item_start = dash + 1;
            while item_start < line.end && matches!(self.input.as_bytes()[item_start], b' ' | b'\t')
            {
                item_start += 1;
            }
            if item_start >= line.end || self.input.as_bytes()[item_start] == b'#' {
                self.pos = line.next;
                let item = self.parse_nested_block_node(indent, false, None, depth + 1)?;
                items.push(item);
                continue;
            }
            let rest = &self.input[item_start..line.end];
            let item_indent = item_start - line.start;
            if is_seq_item(rest) {
                let nested = self.parse_block_sequence_with_first(
                    item_indent,
                    depth + 1,
                    Some((line, item_start)),
                )?;
                items.push(nested);
            } else if looks_like_mapping_line(rest)
                && !rest.starts_with('{')
                && !rest.starts_with('[')
            {
                let (key, value_line, value_start) =
                    self.parse_first_item_mapping_key(&line, item_start, item_indent, depth)?;
                let value =
                    self.parse_node_value(item_indent, &value_line, value_start, depth + 1)?;
                let mut mapping = vec![(key, value)];
                loop {
                    self.skip_ignorable()?;
                    if self.pos >= self.input.len() {
                        break;
                    }
                    let next = self.current_line()?;
                    if next.indent < item_indent {
                        break;
                    }
                    if next.indent > item_indent {
                        return Err(self.error_at("did not find expected key", next.start));
                    }
                    if is_seq_item(next.content) {
                        break;
                    }
                    let (key, value_line, value_start) =
                        self.parse_generic_key_line(item_indent, depth)?;
                    let value =
                        self.parse_node_value(item_indent, &value_line, value_start, depth + 1)?;
                    mapping.push((key, value));
                }
                items.push(Node::Mapping(mapping));
            } else {
                let node = self.parse_inline_node_line(&line, item_start, indent, depth + 1)?;
                items.push(node);
            }
        }
        Ok(Node::Sequence(items))
    }

    fn parse_first_item_mapping_key(
        &mut self,
        line: &LineInfo<'a>,
        content_start: usize,
        item_indent: usize,
        depth: usize,
    ) -> Result<(Node, LineInfo<'a>, usize), ParseError> {
        let bytes = self.input.as_bytes();
        let rest = &self.input[content_start..line.end];
        let (key_value, key_style, mut_cursor) = if rest.starts_with('"') {
            let (value, end) = self.parse_double_quoted_to_end(content_start, line)?;
            (value, ScalarStyle::DoubleQuoted, end)
        } else if rest.starts_with('\'') {
            let (value, end) = self.parse_single_quoted_to_end(content_start, line)?;
            (value, ScalarStyle::SingleQuoted, end)
        } else {
            let (colon_rel, _) = find_mapping_colon(rest, false)
                .ok_or_else(|| self.error_at("could not find expected ':'", line.start))?;
            let raw = rest[..colon_rel].trim_end_matches([' ', '\t']);
            if raw.is_empty() {
                return Err(self.error_at("did not find expected key", line.start));
            }
            validate_plain_scalar_start(raw, rest)?;
            (
                raw.to_string(),
                ScalarStyle::Plain,
                content_start + colon_rel,
            )
        };
        let key = Node::Scalar(Scalar {
            value: key_value,
            style: key_style,
            tag: None,
        });
        let mut colon = mut_cursor;
        while colon < line.end && matches!(bytes[colon], b' ' | b'\t') {
            colon += 1;
        }
        if colon >= line.end || bytes[colon] != b':' {
            return Err(self.error_at("could not find expected ':'", line.start));
        }
        let _ = (item_indent, depth);
        Ok((key, *line, colon + 1))
    }

    fn parse_plain_scalar_line(
        &mut self,
        start: usize,
        line: &LineInfo<'a>,
        parent_indent: usize,
    ) -> Result<String, ParseError> {
        let (first, end) = plain_line_value_with_end(self.input, line, start)?;
        let comment_on_first =
            end < line.end && self.input.as_bytes()[end..line.end].contains(&b'#');
        let mut out = first;
        if comment_on_first {
            self.finish_line_with(end, line)?;
            return Ok(out);
        }
        let mut p = line.next;
        if p < self.input.len() {
            let mut q = p;
            while q < self.input.len() && self.input.as_bytes()[q] == b' ' {
                q += 1;
            }
            if q < self.input.len()
                && !matches!(self.input.as_bytes()[q], b'\r' | b'\n' | b'\t')
                && q - p <= parent_indent
            {
                self.finish_line_with(end, line)?;
                self.pos = p;
                return Ok(out);
            }
        }
        let mut pending_breaks = 0usize;
        loop {
            if p >= self.input.len() {
                break;
            }
            let (lend, lnext) = line_bounds(self.input, p);
            let raw = &self.input[p..lend];
            let indent = raw.bytes().take_while(|&b| b == b' ').count();
            if raw.as_bytes().get(indent) == Some(&b'\t') {
                return Err(
                    self.error_at("found character that cannot start any token", p + indent)
                );
            }
            let content = &raw[indent..];
            if content.is_empty() {
                pending_breaks += 1;
                p = lnext;
                continue;
            }
            if indent <= parent_indent || content.starts_with('#') {
                break;
            }
            let next_line = LineInfo {
                start: p,
                end: lend,
                next: lnext,
                indent,
                content_start: p + indent,
                content,
            };
            let (more, more_end) = plain_line_value_with_end(self.input, &next_line, p + indent)?;
            if pending_breaks > 0 {
                for _ in 0..pending_breaks {
                    out.push('\n');
                }
                pending_breaks = 0;
            } else {
                out.push(' ');
            }
            out.push_str(&more);
            let comment = more_end < lend && self.input.as_bytes()[more_end..lend].contains(&b'#');
            p = lnext;
            if comment {
                break;
            }
        }
        self.finish_line_with(end, line)?;
        self.pos = p;
        Ok(out)
    }

    fn parse_single_quoted_to_end(
        &self,
        start: usize,
        line: &LineInfo<'a>,
    ) -> Result<(String, usize), ParseError> {
        let bytes = self.input.as_bytes();
        let inner = start + 1;
        let limit = line.end.min(bytes.len());
        if inner < limit
            && let Some(offset) = memchr::memchr(b'\'', &bytes[inner..limit])
        {
            let special = inner + offset;
            if bytes.get(special + 1) != Some(&b'\'') {
                return Ok((self.input[inner..special].to_string(), special + 1));
            }
        }
        let mut out = String::new();
        let mut i = start + 1;
        loop {
            if i >= bytes.len() {
                return Err(self.error_at(
                    "while scanning a quoted scalar, found unexpected end of stream",
                    start,
                ));
            }
            match bytes[i] {
                b'\'' => {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        out.push('\'');
                        i += 2;
                        continue;
                    }
                    return Ok((out, i + 1));
                }
                b'\r' | b'\n' => {
                    let (folded, next) = fold_quoted_break(self.input, i);
                    trim_trailing_ws(&mut out);
                    out.push_str(&folded);
                    i = next;
                }
                _ => {
                    let Some(ch) = self.input[i..].chars().next() else {
                        return Err(self.error_at("invalid utf-8", i));
                    };
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
    }

    fn parse_double_quoted_to_end(
        &self,
        start: usize,
        line: &LineInfo<'a>,
    ) -> Result<(String, usize), ParseError> {
        let bytes = self.input.as_bytes();
        let inner = start + 1;
        let limit = line.end.min(bytes.len());
        if inner < limit
            && let Some(offset) = memchr::memchr2(b'"', b'\\', &bytes[inner..limit])
        {
            let special = inner + offset;
            if bytes[special] == b'"' {
                return Ok((self.input[inner..special].to_string(), special + 1));
            }
        }
        let mut out = String::new();
        let mut protected_len = 0usize;
        let mut i = start + 1;
        loop {
            if i >= bytes.len() {
                return Err(self.error_at(
                    "while scanning a quoted scalar, found unexpected end of stream",
                    start,
                ));
            }
            match bytes[i] {
                b'"' => return Ok((out, i + 1)),
                b'\\' => {
                    if i + 1 >= bytes.len() {
                        return Err(self.error_at(
                            "while scanning a quoted scalar, found unexpected end of stream",
                            i,
                        ));
                    }
                    match bytes[i + 1] {
                        b'\r' | b'\n' => {
                            let (breaks, next) = count_quoted_breaks(self.input, i + 1);
                            if breaks > 1 {
                                out.push_str(&"\n".repeat(breaks - 1));
                            }
                            i = next;
                        }
                        b'0' => {
                            out.push('\0');
                            i += 2;
                        }
                        b'a' => {
                            out.push('\u{07}');
                            i += 2;
                        }
                        b'b' => {
                            out.push('\u{08}');
                            i += 2;
                        }
                        b't' => {
                            out.push('\t');
                            i += 2;
                        }
                        b'n' => {
                            out.push('\n');
                            i += 2;
                        }
                        b'v' => {
                            out.push('\u{0b}');
                            i += 2;
                        }
                        b'f' => {
                            out.push('\u{0c}');
                            i += 2;
                        }
                        b'r' => {
                            out.push('\r');
                            i += 2;
                        }
                        b'e' => {
                            out.push('\u{1b}');
                            i += 2;
                        }
                        b' ' => {
                            out.push(' ');
                            i += 2;
                        }
                        b'"' => {
                            out.push('"');
                            i += 2;
                        }
                        b'/' => {
                            out.push('/');
                            i += 2;
                        }
                        b'\\' => {
                            out.push('\\');
                            i += 2;
                        }
                        b'N' => {
                            out.push('\u{85}');
                            i += 2;
                        }
                        b'_' => {
                            out.push('\u{a0}');
                            i += 2;
                        }
                        b'L' => {
                            out.push('\u{2028}');
                            i += 2;
                        }
                        b'P' => {
                            out.push('\u{2029}');
                            i += 2;
                        }
                        b'x' | b'u' | b'U' => {
                            let digits = match bytes[i + 1] {
                                b'x' => 2,
                                b'u' => 4,
                                _ => 8,
                            };
                            let start_hex = i + 2;
                            let end_hex = start_hex + digits;
                            if end_hex > bytes.len()
                                || !bytes[start_hex..end_hex]
                                    .iter()
                                    .all(|b| b.is_ascii_hexdigit())
                            {
                                return Err(self.error_at(
                                    "did not find expected hexadecimal number",
                                    start_hex,
                                ));
                            }
                            let value = u32::from_str_radix(&self.input[start_hex..end_hex], 16)
                                .map_err(|_| {
                                    self.error_at(
                                        "found invalid Unicode character escape code",
                                        start_hex,
                                    )
                                })?;
                            let ch = char::from_u32(value).ok_or_else(|| {
                                self.error_at(
                                    "found invalid Unicode character escape code",
                                    start_hex,
                                )
                            })?;
                            out.push(ch);
                            i = end_hex;
                        }
                        _ => {
                            return Err(self.error_at("found unknown escape character", i + 1));
                        }
                    }
                    protected_len = out.len();
                }
                b'\r' | b'\n' => {
                    let (folded, next) = fold_quoted_break(self.input, i);
                    let mut len = out.len();
                    while len > protected_len
                        && (out[..len].ends_with(' ') || out[..len].ends_with('\t'))
                    {
                        len -= 1;
                    }
                    out.truncate(len);
                    out.push_str(&folded);
                    protected_len = out.len();
                    i = next;
                }
                _ => {
                    let Some(ch) = self.input[i..].chars().next() else {
                        return Err(self.error_at("invalid utf-8", i));
                    };
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
        }
    }

    fn parse_block_scalar(
        &mut self,
        header_pos: usize,
        line: &LineInfo<'a>,
        parent_indent: usize,
    ) -> Result<(String, ScalarStyle), ParseError> {
        self.parse_block_scalar_with_line(header_pos, line, parent_indent)
    }

    fn parse_block_scalar_with_line(
        &mut self,
        header_pos: usize,
        line: &LineInfo<'a>,
        parent_indent: usize,
    ) -> Result<(String, ScalarStyle), ParseError> {
        let header = &self.input[header_pos..line.end];
        let (style, chomp, explicit) = parse_block_header(header)
            .ok_or_else(|| self.error_at("invalid block scalar header", header_pos))?;
        let literal = style == ScalarStyle::Literal;
        let content_start_hint = line.next;
        let bytes = self.input.as_bytes();
        let mut content_indent = explicit.map(|n| parent_indent + n);
        if let Some(indent) = content_indent
            && indent <= parent_indent
        {
            return Err(self.error_at("invalid block scalar indentation", header_pos));
        }
        if content_indent.is_none() {
            let mut probe = content_start_hint;
            loop {
                if probe >= bytes.len() {
                    break;
                }
                let (end, next) = line_bounds(self.input, probe);
                let raw = &self.input[probe..end];
                let indent = raw.bytes().take_while(|&b| b == b' ').count();
                let rest = &raw[indent..];
                if rest.bytes().all(|b| b == b' ' || b == b'\t') {
                    probe = next;
                    continue;
                }
                if indent <= parent_indent {
                    break;
                }
                content_indent = Some(indent);
                break;
            }
        }
        let Some(content_indent) = content_indent else {
            self.pos = content_start_hint;
            return Ok((String::new(), style));
        };

        let mut result = String::new();
        let mut p = content_start_hint;
        let mut saw_content = false;
        let mut pending_breaks = 0usize;
        let mut pending_content_breaks = 0usize;
        let mut last_terminated = false;
        let mut prev_more = false;
        while p < bytes.len() {
            let (end, next) = line_bounds(self.input, p);
            let raw = &self.input[p..end];
            let indent = raw.bytes().take_while(|&b| b == b' ').count();
            let terminated = next > end;
            if indent <= content_indent && raw[indent..].bytes().all(|b| b == b' ' || b == b'\t') {
                if saw_content {
                    pending_content_breaks += 1;
                } else {
                    pending_breaks += 1;
                }
                p = next;
                continue;
            }
            if indent < content_indent {
                break;
            }
            let text = &raw[content_indent..];
            let more = indent > content_indent;
            if literal {
                if !saw_content {
                    for _ in 0..pending_breaks {
                        result.push('\n');
                    }
                } else {
                    result.push('\n');
                    for _ in 0..pending_content_breaks {
                        result.push('\n');
                    }
                }
            } else if !saw_content {
                for _ in 0..pending_breaks {
                    result.push('\n');
                }
            } else if pending_content_breaks == 0 && !prev_more && !more {
                result.push(' ');
            } else if prev_more || more {
                result.push('\n');
                for _ in 0..pending_content_breaks {
                    result.push('\n');
                }
            } else {
                for _ in 0..pending_content_breaks {
                    result.push('\n');
                }
            }
            pending_content_breaks = 0;
            pending_breaks = 0;
            result.push_str(text);
            saw_content = true;
            last_terminated = terminated;
            prev_more = more;
            p = next;
        }
        match chomp {
            Chomp::Strip => {}
            Chomp::Clip => {
                if saw_content && last_terminated {
                    result.push('\n');
                }
            }
            Chomp::Keep => {
                if saw_content {
                    if last_terminated {
                        result.push('\n');
                    }
                    for _ in 0..pending_content_breaks {
                        result.push('\n');
                    }
                } else {
                    for _ in 0..pending_breaks {
                        result.push('\n');
                    }
                }
            }
        }
        self.pos = p;
        Ok((result, style))
    }

    fn finish_line_with(&mut self, cursor: usize, line: &LineInfo<'a>) -> Result<(), ParseError> {
        let bytes = self.input.as_bytes();
        let mut i = cursor.min(line.end);
        while i < line.end && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < line.end && bytes[i] != b'#' {
            return Err(self.error_at("did not find expected key", i));
        }
        self.pos = line.next;
        Ok(())
    }

    fn finish_line_at(&mut self, cursor: usize) -> Result<(), ParseError> {
        let line = self.line_containing(cursor)?;
        self.finish_line_with(cursor, &line)
    }

    fn line_containing(&self, pos: usize) -> Result<LineInfo<'a>, ParseError> {
        if let Some(line) = self.line_cache.get()
            && pos >= line.start
            && pos <= line.end
        {
            return Ok(line);
        }
        let bytes = self.input.as_bytes();
        let mut start = pos.min(bytes.len());
        while start > 0 && !matches!(bytes[start - 1], b'\n' | b'\r') {
            start -= 1;
        }
        let line = self.line_at(start)?;
        self.line_cache.set(Some(line));
        Ok(line)
    }

    fn lookup_alias(&mut self, name: &str, pos: usize) -> Result<String, ParseError> {
        let node = self.lookup_alias_node(name, pos, 0)?;
        decode_string_node(node)
    }

    fn lookup_alias_node(
        &mut self,
        name: &str,
        pos: usize,
        depth: usize,
    ) -> Result<Node, ParseError> {
        let Some(node) = self.anchors.get(name) else {
            return Err(self.error_at("unknown anchor", pos));
        };
        if matches!(node, Node::Pending) {
            return Ok(Node::Pending);
        }
        node.clone_with_budget(&mut self.alias_budget, depth)
    }

    fn parse_flow_node(&mut self, cursor: &mut usize, depth: usize) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error_at("recursion limit exceeded", *cursor));
        }
        self.flow_skip_ws(cursor)?;
        if *cursor >= self.input.len() {
            return Err(self.error_at("did not find expected node content", *cursor));
        }
        let (anchor, tag) = self.parse_flow_properties(cursor)?;
        self.flow_skip_ws(cursor)?;
        if *cursor >= self.input.len() {
            return Err(self.error_at("did not find expected node content", *cursor));
        }
        let byte = self.input.as_bytes()[*cursor];
        let mut node = match byte {
            b'{' => self.parse_flow_mapping(cursor, depth + 1)?,
            b'[' => self.parse_flow_sequence(cursor, depth + 1)?,
            b'\'' => {
                let line = self.line_containing(*cursor)?;
                let (value, end) = self.parse_single_quoted_to_end(*cursor, &line)?;
                *cursor = end;
                Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::SingleQuoted,
                    tag: tag.clone(),
                })
            }
            b'"' => {
                let line = self.line_containing(*cursor)?;
                let (value, end) = self.parse_double_quoted_to_end(*cursor, &line)?;
                *cursor = end;
                Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::DoubleQuoted,
                    tag: tag.clone(),
                })
            }
            b'*' => {
                let start = *cursor + 1;
                let mut end = start;
                while end < self.input.len()
                    && !matches!(
                        self.input.as_bytes()[end],
                        b' ' | b'\t' | b'\r' | b'\n' | b',' | b'[' | b']' | b'{' | b'}' | b':'
                    )
                {
                    end += 1;
                }
                let name = &self.input[start..end];
                let node = self.lookup_alias_node(name, *cursor, depth)?;
                *cursor = end;
                node
            }
            b',' | b']' | b'}' => {
                return Err(self.error_at("did not find expected node content", *cursor));
            }
            _ => {
                let (value, end) = self.parse_flow_plain_scalar(*cursor)?;
                *cursor = end;
                Node::Scalar(Scalar {
                    value,
                    style: ScalarStyle::Plain,
                    tag: tag.clone(),
                })
            }
        };
        if let Some(anchor) = anchor {
            node = self.register_anchor_with_tag(anchor, tag, node, depth)?;
        } else if let Some(tag) = tag {
            apply_tag(&mut node, tag);
        }
        Ok(node)
    }

    fn register_anchor_with_tag(
        &mut self,
        anchor: &str,
        tag: Option<String>,
        mut node: Node,
        depth: usize,
    ) -> Result<Node, ParseError> {
        if let Some(tag) = tag {
            apply_tag(&mut node, tag);
        }
        let stored = node.clone_with_budget(&mut self.alias_budget, depth)?;
        self.anchors.insert(anchor.to_string(), stored);
        Ok(node)
    }

    fn parse_flow_properties(
        &self,
        cursor: &mut usize,
    ) -> Result<(Option<&'a str>, Option<String>), ParseError> {
        let bytes = self.input.as_bytes();
        let mut anchor: Option<&'a str> = None;
        let mut tag: Option<String> = None;
        loop {
            self.flow_skip_ws(cursor)?;
            if *cursor >= bytes.len() {
                break;
            }
            match bytes[*cursor] {
                b'&' => {
                    let start = *cursor + 1;
                    let mut end = start;
                    while end < bytes.len()
                        && !matches!(
                            bytes[end],
                            b' ' | b'\t' | b'\r' | b'\n' | b',' | b'[' | b']' | b'{' | b'}'
                        )
                    {
                        end += 1;
                    }
                    if end == start {
                        return Err(self.error_at("did not find expected anchor name", *cursor));
                    }
                    anchor = Some(&self.input[start..end]);
                    *cursor = end;
                }
                b'!' => {
                    let start = *cursor;
                    let mut end = start + 1;
                    if bytes.get(end) == Some(&b'<') {
                        end += 1;
                        while end < bytes.len() && bytes[end] != b'>' {
                            end += 1;
                        }
                        if end >= bytes.len() {
                            return Err(self.error_at("unclosed tag", start));
                        }
                        end += 1;
                    } else {
                        while end < bytes.len()
                            && !matches!(
                                bytes[end],
                                b' ' | b'\t' | b'\r' | b'\n' | b',' | b'[' | b']' | b'{' | b'}'
                            )
                        {
                            end += 1;
                        }
                    }
                    tag = Some(self.input[start..end].to_string());
                    *cursor = end;
                }
                _ => break,
            }
        }
        Ok((anchor, tag))
    }

    fn flow_skip_ws(&self, cursor: &mut usize) -> Result<(), ParseError> {
        let bytes = self.input.as_bytes();
        loop {
            while *cursor < bytes.len() && matches!(bytes[*cursor], b' ' | b'\t' | b'\r' | b'\n') {
                *cursor += 1;
            }
            if *cursor < bytes.len() && bytes[*cursor] == b'#' {
                while *cursor < bytes.len() && !matches!(bytes[*cursor], b'\r' | b'\n') {
                    *cursor += 1;
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn parse_flow_mapping(&mut self, cursor: &mut usize, depth: usize) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error_at("recursion limit exceeded", *cursor));
        }
        let bytes = self.input.as_bytes();
        *cursor += 1;
        let mut entries = Vec::new();
        loop {
            self.flow_skip_ws(cursor)?;
            if *cursor >= bytes.len() {
                return Err(self.error_at("did not find expected '}'", *cursor));
            }
            if bytes[*cursor] == b'}' {
                *cursor += 1;
                break;
            }
            let key = self.parse_flow_node(cursor, depth)?;
            self.flow_skip_ws(cursor)?;
            let mut has_colon = false;
            if *cursor < bytes.len() && bytes[*cursor] == b':' {
                has_colon = true;
                *cursor += 1;
            }
            let value = if has_colon {
                self.flow_skip_ws(cursor)?;
                if *cursor >= bytes.len() {
                    return Err(self.error_at("did not find expected node content", *cursor));
                }
                if matches!(bytes[*cursor], b',' | b'}') {
                    Node::empty_scalar(None)
                } else {
                    self.parse_flow_node(cursor, depth)?
                }
            } else {
                Node::empty_scalar(None)
            };
            entries.push((key, value));
            self.flow_skip_ws(cursor)?;
            if *cursor >= bytes.len() {
                return Err(self.error_at("did not find expected '}'", *cursor));
            }
            match bytes[*cursor] {
                b',' => {
                    *cursor += 1;
                    self.flow_skip_ws(cursor)?;
                    if *cursor < bytes.len() && bytes[*cursor] == b'}' {
                        *cursor += 1;
                        break;
                    }
                }
                b'}' => {
                    *cursor += 1;
                    break;
                }
                _ => return Err(self.error_at("did not find expected ',' or '}'", *cursor)),
            }
        }
        Ok(Node::Mapping(entries))
    }

    fn parse_flow_sequence(
        &mut self,
        cursor: &mut usize,
        depth: usize,
    ) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(self.error_at("recursion limit exceeded", *cursor));
        }
        let bytes = self.input.as_bytes();
        *cursor += 1;
        let mut items = Vec::new();
        loop {
            self.flow_skip_ws(cursor)?;
            if *cursor >= bytes.len() {
                return Err(self.error_at("did not find expected ']'", *cursor));
            }
            if bytes[*cursor] == b']' {
                *cursor += 1;
                break;
            }
            let item = self.parse_flow_node(cursor, depth)?;
            items.push(item);
            self.flow_skip_ws(cursor)?;
            if *cursor >= bytes.len() {
                return Err(self.error_at("did not find expected ']'", *cursor));
            }
            match bytes[*cursor] {
                b',' => {
                    *cursor += 1;
                    self.flow_skip_ws(cursor)?;
                    if *cursor < bytes.len() && bytes[*cursor] == b']' {
                        *cursor += 1;
                        break;
                    }
                }
                b']' => {
                    *cursor += 1;
                    break;
                }
                _ => return Err(self.error_at("did not find expected ',' or ']'", *cursor)),
            }
        }
        Ok(Node::Sequence(items))
    }

    fn parse_flow_plain_scalar(&self, start: usize) -> Result<(String, usize), ParseError> {
        let bytes = self.input.as_bytes();
        let mut i = start;
        let mut out = String::new();
        let mut prev_space = false;
        while i < bytes.len() {
            let b = bytes[i];
            match b {
                b',' | b']' | b'}' => break,
                b'[' | b'{' => break,
                b':' => {
                    let next = bytes.get(i + 1).copied();
                    if next.is_none()
                        || matches!(
                            next,
                            Some(b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}')
                        )
                    {
                        break;
                    }
                    out.push(':');
                    i += 1;
                    prev_space = false;
                }
                b'#' if prev_space => break,
                b'\r' | b'\n' => {
                    let (folded, next) = fold_quoted_break(self.input, i);
                    trim_trailing_ws(&mut out);
                    out.push_str(&folded);
                    i = next;
                    prev_space = false;
                }
                b' ' | b'\t' => {
                    out.push(' ');
                    i += 1;
                    prev_space = true;
                }
                _ => {
                    let Some(ch) = self.input[i..].chars().next() else {
                        return Err(self.error_at("invalid utf-8", i));
                    };
                    out.push(ch);
                    i += ch.len_utf8();
                    prev_space = false;
                }
            }
        }
        let value = out.trim_end_matches(' ').to_string();
        if value.is_empty() {
            return Err(self.error_at("did not find expected node content", start));
        }
        validate_plain_scalar_start(&value, &self.input[start..])
            .map_err(|error| ParseError::at(error.message, self.input, start))?;
        Ok((value, i))
    }
}

impl Node {
    fn allocation_bytes(&self) -> usize {
        match self {
            Node::Pending => 0,
            Node::Scalar(scalar) => scalar
                .value
                .len()
                .saturating_add(scalar.tag.as_deref().map_or(0, str::len))
                .saturating_add(NODE_OVERHEAD),
            Node::Mapping(entries) => entries
                .len()
                .saturating_mul(std::mem::size_of::<(Node, Node)>())
                .saturating_add(NODE_OVERHEAD),
            Node::Sequence(items) => items
                .len()
                .saturating_mul(std::mem::size_of::<Node>())
                .saturating_add(NODE_OVERHEAD),
        }
    }

    fn charge_budget(budget: &mut usize, bytes: usize) -> Result<(), ParseError> {
        if *budget < bytes {
            return Err(ParseError::message("repetition limit exceeded"));
        }
        *budget -= bytes;
        Ok(())
    }

    fn clone_with_budget(&self, budget: &mut usize, depth: usize) -> Result<Node, ParseError> {
        if depth > MAX_DEPTH {
            return Err(ParseError::message("recursion limit exceeded"));
        }
        Self::charge_budget(budget, self.allocation_bytes())?;
        Ok(match self {
            Node::Scalar(scalar) => Node::Scalar(scalar.clone()),
            Node::Mapping(entries) => {
                let mut cloned = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    cloned.push((
                        key.clone_with_budget(budget, depth + 1)?,
                        value.clone_with_budget(budget, depth + 1)?,
                    ));
                }
                Node::Mapping(cloned)
            }
            Node::Sequence(items) => {
                let mut cloned = Vec::with_capacity(items.len());
                for item in items {
                    cloned.push(item.clone_with_budget(budget, depth + 1)?);
                }
                Node::Sequence(cloned)
            }
            Node::Pending => Node::Pending,
        })
    }
}

fn attach_anchor_node(
    node: &mut Node,
    tag: Option<String>,
    name: &str,
    anchors: &mut HashMap<String, Node>,
    budget: &mut usize,
    depth: usize,
) -> Result<Node, ParseError> {
    if let Some(tag) = tag {
        apply_tag(node, tag);
    }
    let stored = node.clone_with_budget(budget, depth)?;
    anchors.insert(name.to_string(), stored);
    node.clone_with_budget(budget, depth)
}

fn apply_tag(node: &mut Node, tag: String) {
    if let Node::Scalar(scalar) = node
        && scalar.tag.is_none()
    {
        scalar.tag = Some(tag);
    }
}

fn is_doc_start(content: &str) -> bool {
    if !content.starts_with("---") {
        return false;
    }
    let rest = &content[3..];
    rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') || rest.starts_with('#')
}

fn is_doc_end(content: &str) -> bool {
    if !content.starts_with("...") {
        return false;
    }
    let rest = &content[3..];
    rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') || rest.starts_with('#')
}

fn is_seq_item(content: &str) -> bool {
    content == "-" || content.starts_with("- ") || content.starts_with("-\t")
}

fn is_explicit_key_line(content: &str) -> bool {
    content == "?" || content.starts_with("? ") || content.starts_with("?\t")
}

fn is_explicit_value_line(content: &str) -> bool {
    content == ":"
        || content.starts_with(": ")
        || content.starts_with(":\t")
        || content.starts_with(":#")
}

fn looks_like_mapping_line(content: &str) -> bool {
    if content.starts_with('{') || content.starts_with('[') {
        return flow_followed_by_colon(content);
    }
    if content.starts_with("---") || content.starts_with("...") || is_seq_item(content) {
        return false;
    }
    if is_explicit_key_line(content) {
        return true;
    }
    if content.starts_with('"') {
        if let Some(close) = find_quoted_end(content, b'"') {
            let rest = content[close..].trim_start_matches([' ', '\t']);
            return rest.starts_with(':');
        }
        return false;
    }
    if content.starts_with('\'') {
        if let Some(close) = find_quoted_end(content, b'\'') {
            let rest = content[close..].trim_start_matches([' ', '\t']);
            return rest.starts_with(':');
        }
        return false;
    }
    if content.starts_with('&') || content.starts_with('!') {
        return content.contains(':');
    }
    find_mapping_colon(content, false).is_some()
}

fn flow_followed_by_colon(content: &str) -> bool {
    let bytes = content.as_bytes();
    let mut stack = Vec::new();
    let mut i = 0usize;
    let mut quote = 0u8;
    while i < bytes.len() {
        let b = bytes[i];
        if quote == b'"' {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if quote == b'\'' {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = b,
            b'[' | b'{' => stack.push(b),
            b']' | b'}' => {
                let open = if b == b']' { b'[' } else { b'{' };
                if stack.pop() != Some(open) {
                    return false;
                }
                if stack.is_empty() {
                    let mut rest = i + 1;
                    while rest < bytes.len() && matches!(bytes[rest], b' ' | b'\t') {
                        rest += 1;
                    }
                    return rest < bytes.len()
                        && bytes[rest] == b':'
                        && (rest + 1 == bytes.len()
                            || matches!(bytes[rest + 1], b' ' | b'\t' | b'\r' | b'\n'));
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn find_quoted_end(content: &str, quote: u8) -> Option<usize> {
    let bytes = content.as_bytes();
    let mut i = 1usize;
    while i < bytes.len() {
        if quote == b'"' && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            if quote == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn find_plain_colon(content: &str) -> Option<usize> {
    let bytes = content.as_bytes();
    let mut search = 0usize;
    while let Some(offset) = memchr::memchr(b':', &bytes[search..]) {
        let colon = search + offset;
        let next = bytes.get(colon + 1).copied();
        if next.is_none() || matches!(next, Some(b' ' | b'\t')) {
            return Some(colon);
        }
        search = colon + 1;
    }
    None
}

fn find_mapping_colon(content: &str, flow: bool) -> Option<(usize, usize)> {
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut quote = 0u8;
    while i < bytes.len() {
        let b = bytes[i];
        if quote == b'"' {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if quote == b'\'' {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => {
                quote = b;
                i += 1;
            }
            b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => return None,
            b':' => {
                let next = bytes.get(i + 1).copied();
                if next.is_none()
                    || matches!(next, Some(b' ' | b'\t' | b'\r' | b'\n'))
                    || (flow && matches!(next, Some(b',' | b']' | b'}' | b'[' | b'{')))
                {
                    return Some((i, i + 1));
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn inline_start(input: &str, line: &LineInfo<'_>, value_start: usize) -> Option<usize> {
    let mut i = value_start.min(line.end);
    while i < line.end && matches!(input.as_bytes()[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= line.end || input.as_bytes()[i] == b'#' {
        None
    } else {
        Some(i)
    }
}

fn plain_line_value_with_end(
    input: &str,
    line: &LineInfo<'_>,
    start: usize,
) -> Result<(String, usize), ParseError> {
    let bytes = input.as_bytes();
    let slice = &input[start..line.end];
    if !slice.contains([' ', '\t', '#']) {
        let mut colon_search = 0usize;
        while let Some(offset) = memchr::memchr(b':', &slice.as_bytes()[colon_search..]) {
            let colon = colon_search + offset;
            let next = slice.as_bytes().get(colon + 1).copied();
            if next.is_none() || matches!(next, Some(b' ' | b'\t')) {
                return Err(ParseError::at(
                    "mapping values are not allowed in this context",
                    input,
                    start + colon,
                ));
            }
            colon_search = colon + 1;
        }
        validate_plain_scalar_start(slice, slice)
            .map_err(|error| ParseError::at(error.message, input, start))?;
        return Ok((slice.to_string(), line.end));
    }
    let mut i = start;
    let mut out = String::new();
    let mut prev_space = false;
    while i < line.end {
        let b = bytes[i];
        match b {
            b'#' if prev_space => break,
            b':' => {
                let next = bytes.get(i + 1).copied();
                if i + 1 >= line.end || matches!(next, Some(b' ' | b'\t')) {
                    return Err(ParseError::at(
                        "mapping values are not allowed in this context",
                        input,
                        i,
                    ));
                }
                out.push(':');
                i += 1;
                prev_space = false;
            }
            b' ' => {
                out.push(' ');
                i += 1;
                prev_space = true;
            }
            b'\t' => {
                out.push('\t');
                i += 1;
                prev_space = true;
            }
            _ => {
                let Some(ch) = input[i..].chars().next() else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
                prev_space = false;
            }
        }
    }
    let value = out.trim_end_matches([' ', '\t']).to_string();
    if value.is_empty() {
        return Ok((String::new(), i));
    }
    validate_plain_scalar_start(&value, &input[start..])
        .map_err(|error| ParseError::at(error.message, input, start))?;
    Ok((value, i))
}

fn validate_plain_scalar_start(value: &str, _context: &str) -> Result<(), ParseError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return Ok(());
    }
    match bytes[0] {
        b'!' | b'&' | b'*' | b'|' | b'>' | b'%' | b'@' | b'`' | b'\'' | b'"' | b'{' | b'}'
        | b'[' | b']' | b',' | b'#' => Err(ParseError::message(
            "found character that cannot start any token",
        )),
        b'-' | b':' | b'?' => {
            if bytes.len() == 1 || matches!(bytes[1], b' ' | b'\t') {
                Err(ParseError::message(
                    "found character that cannot start any token",
                ))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

fn is_plain_null(value: &str, style: ScalarStyle) -> bool {
    if style != ScalarStyle::Plain {
        return false;
    }
    matches!(value, "" | "null" | "Null" | "NULL" | "~")
}

fn scalar_type_name(scalar: &Scalar) -> String {
    if scalar.style == ScalarStyle::Plain && is_plain_null(&scalar.value, scalar.style) {
        "unit value".to_string()
    } else {
        format!("string {:?}", scalar.value)
    }
}

fn trim_trailing_ws(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
}

fn count_quoted_breaks(input: &str, break_pos: usize) -> (usize, usize) {
    let bytes = input.as_bytes();
    let mut i = break_pos;
    let mut breaks = 0usize;
    loop {
        if i >= bytes.len() {
            breaks += 1;
            break;
        }
        if matches!(bytes[i], b'\r' | b'\n') {
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
            breaks += 1;
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
        } else {
            if breaks == 0 {
                breaks = 1;
            }
            break;
        }
    }
    (breaks, i)
}

fn fold_quoted_break(input: &str, break_pos: usize) -> (String, usize) {
    let (breaks, i) = count_quoted_breaks(input, break_pos);
    if breaks <= 1 {
        (" ".to_string(), i)
    } else {
        ("\n".repeat(breaks - 1), i)
    }
}

enum Chomp {
    Strip,
    Clip,
    Keep,
}

fn parse_block_header(header: &str) -> Option<(ScalarStyle, Chomp, Option<usize>)> {
    let bytes = header.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let style = match bytes[0] {
        b'|' => ScalarStyle::Literal,
        b'>' => ScalarStyle::Folded,
        _ => return None,
    };
    let mut i = 1usize;
    let mut chomp = None;
    let mut indent = None;
    while i < bytes.len() {
        match bytes[i] {
            b'-' => {
                if chomp.is_some() {
                    return None;
                }
                chomp = Some(Chomp::Strip);
                i += 1;
            }
            b'+' => {
                if chomp.is_some() {
                    return None;
                }
                chomp = Some(Chomp::Keep);
                i += 1;
            }
            b'1'..=b'9' => {
                if indent.is_some() {
                    return None;
                }
                indent = Some((bytes[i] - b'0') as usize);
                i += 1;
            }
            b' ' | b'\t' => {
                let rest = header[i..].trim_start_matches([' ', '\t']);
                if !rest.is_empty() && !rest.starts_with('#') {
                    return None;
                }
                return Some((style, chomp.unwrap_or(Chomp::Clip), indent));
            }
            b'#' if i > 1 => {
                return Some((style, chomp.unwrap_or(Chomp::Clip), indent));
            }
            _ => return None,
        }
    }
    Some((style, chomp.unwrap_or(Chomp::Clip), indent))
}

fn decode_root_map(node: Node) -> Result<BTreeMap<String, Entry>, ParseError> {
    match node {
        Node::Mapping(entries) => {
            let mut out = BTreeMap::new();
            for (key, value) in entries {
                let key = decode_string_node(key)?;
                let entry = decode_entry(value, &key)?;
                out.insert(key, entry);
            }
            Ok(out)
        }
        Node::Sequence(_) => Err(ParseError::message(
            "invalid type: sequence, expected a map",
        )),
        Node::Scalar(scalar) => {
            if scalar.style == ScalarStyle::Plain && scalar.value.is_empty() {
                Ok(BTreeMap::new())
            } else if scalar.style == ScalarStyle::Plain
                && matches!(scalar.value.as_str(), "null" | "Null" | "NULL" | "~")
            {
                Err(ParseError::message(
                    "invalid type: unit value, expected a map",
                ))
            } else {
                Err(ParseError::message(format!(
                    "invalid type: string {:?}, expected a map",
                    scalar.value
                )))
            }
        }
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}

fn decode_string_node(node: Node) -> Result<String, ParseError> {
    match node {
        Node::Scalar(scalar) => Ok(scalar.value),
        Node::Mapping(_) => Err(ParseError::message("invalid type: map, expected a string")),
        Node::Sequence(_) => Err(ParseError::message(
            "invalid type: sequence, expected a string",
        )),
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}

fn node_option_is_none(scalar: &Scalar) -> Result<bool, ParseError> {
    if scalar.style != ScalarStyle::Plain {
        return Ok(false);
    }
    if let Some(tag) = scalar.tag.as_deref() {
        let tag = tag.trim_start_matches('!');
        if tag == "null" || tag == "tag:yaml.org,2002:null" {
            if matches!(scalar.value.as_str(), "null" | "Null" | "NULL" | "~") {
                return Ok(true);
            }
            return Err(ParseError::message(format!(
                "invalid value: string {:?}, expected null",
                scalar.value
            )));
        }
        return Ok(false);
    }
    Ok(matches!(
        scalar.value.as_str(),
        "" | "null" | "Null" | "NULL" | "~"
    ))
}

fn decode_option_string_node(node: Node) -> Result<Option<String>, ParseError> {
    match node {
        Node::Scalar(scalar) => {
            if node_option_is_none(&scalar)? {
                Ok(None)
            } else {
                Ok(Some(scalar.value))
            }
        }
        Node::Mapping(_) => Err(ParseError::message("invalid type: map, expected a string")),
        Node::Sequence(_) => Err(ParseError::message(
            "invalid type: sequence, expected a string",
        )),
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}

fn decode_option_bool_node(node: Node) -> Result<Option<bool>, ParseError> {
    match node {
        Node::Scalar(scalar) => {
            if node_option_is_none(&scalar)? {
                return Ok(None);
            }
            if scalar.style != ScalarStyle::Plain {
                return Err(ParseError::message(format!(
                    "invalid type: string {:?}, expected a boolean",
                    scalar.value
                )));
            }
            match scalar.value.as_str() {
                "true" | "True" | "TRUE" => Ok(Some(true)),
                "false" | "False" | "FALSE" => Ok(Some(false)),
                _ => Err(ParseError::message(format!(
                    "invalid type: string {:?}, expected a boolean",
                    scalar.value
                ))),
            }
        }
        Node::Mapping(_) => Err(ParseError::message("invalid type: map, expected a boolean")),
        Node::Sequence(_) => Err(ParseError::message(
            "invalid type: sequence, expected a boolean",
        )),
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}

fn decode_option_string_map_node(
    node: Node,
) -> Result<Option<BTreeMap<String, String>>, ParseError> {
    match node {
        Node::Scalar(scalar) => {
            if node_option_is_none(&scalar)? {
                Ok(None)
            } else {
                Err(ParseError::message("invalid type: string, expected a map"))
            }
        }
        Node::Mapping(entries) => {
            let mut map = BTreeMap::new();
            for (key, value) in entries {
                let key = decode_string_node(key)?;
                let value = decode_string_node(value)?;
                map.insert(key, value);
            }
            Ok(Some(map))
        }
        Node::Sequence(_) => Err(ParseError::message(
            "invalid type: sequence, expected a map",
        )),
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}

fn decode_option_meta_map_node(
    node: Node,
) -> Result<Option<BTreeMap<String, DependencyMeta>>, ParseError> {
    match node {
        Node::Scalar(scalar) => {
            if node_option_is_none(&scalar)? {
                Ok(None)
            } else {
                Err(ParseError::message("invalid type: string, expected a map"))
            }
        }
        Node::Mapping(entries) => {
            let mut map = BTreeMap::new();
            for (key, value) in entries {
                let key = decode_string_node(key)?;
                let value = decode_meta_node(value)?;
                map.insert(key, value);
            }
            Ok(Some(map))
        }
        Node::Sequence(_) => Err(ParseError::message(
            "invalid type: sequence, expected a map",
        )),
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}

fn decode_meta_node(node: Node) -> Result<DependencyMeta, ParseError> {
    match node {
        Node::Scalar(scalar) => {
            if scalar.style == ScalarStyle::Plain && scalar.value.is_empty() {
                Ok(DependencyMeta::default())
            } else if scalar.style == ScalarStyle::Plain
                && matches!(scalar.value.as_str(), "null" | "Null" | "NULL" | "~")
            {
                Err(ParseError::message(
                    "invalid type: unit value, expected struct DependencyMeta",
                ))
            } else {
                Err(ParseError::message(format!(
                    "invalid type: string {:?}, expected struct DependencyMeta",
                    scalar.value
                )))
            }
        }
        Node::Mapping(entries) => {
            let mut meta = DependencyMeta::default();
            let mut seen = 0u8;
            for (key, value) in entries {
                let field = decode_string_node(key)?;
                let bit = match field.as_str() {
                    "optional" => 1,
                    "unplugged" => 2,
                    "built" => 4,
                    _ => 0,
                };
                if bit != 0 {
                    if seen & bit != 0 {
                        return Err(ParseError::message(format!("duplicate field `{field}`")));
                    }
                    seen |= bit;
                }
                match field.as_str() {
                    "optional" => meta.optional = decode_option_bool_node(value)?,
                    "unplugged" => meta.unplugged = decode_option_bool_node(value)?,
                    "built" => meta.built = decode_option_bool_node(value)?,
                    _ => {}
                }
            }
            Ok(meta)
        }
        Node::Sequence(_) => Err(ParseError::message(
            "invalid type: sequence, expected struct DependencyMeta",
        )),
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}

fn decode_entry(node: Node, key: &str) -> Result<Entry, ParseError> {
    match node {
        Node::Scalar(scalar) => {
            if scalar.style == ScalarStyle::Plain && scalar.value.is_empty() {
                return Err(ParseError::message(format!(
                    "{key}: missing field `version`"
                )));
            }
            let type_name = if scalar.style == ScalarStyle::Plain
                && matches!(scalar.value.as_str(), "null" | "Null" | "NULL" | "~")
            {
                "unit value".to_string()
            } else {
                format!("string {:?}", scalar.value)
            };
            Err(ParseError::message(format!(
                "{key}: invalid type: {type_name}, expected struct Entry"
            )))
        }
        Node::Sequence(_) => Err(ParseError::message(format!(
            "{key}: invalid type: sequence, expected struct Entry"
        ))),
        Node::Mapping(entries) => {
            let mut entry = Entry::default();
            let mut version = None;
            let mut seen = 0u16;
            for (field_node, value) in entries {
                let field = decode_string_node(field_node)?;
                let bit = match field.as_str() {
                    "version" => 1 << 0,
                    "languageName" => 1 << 1,
                    "dependencies" => 1 << 2,
                    "peerDependencies" => 1 << 3,
                    "dependenciesMeta" => 1 << 4,
                    "peerDependenciesMeta" => 1 << 5,
                    "bin" => 1 << 6,
                    "linkType" => 1 << 7,
                    "resolution" => 1 << 8,
                    "checksum" => 1 << 9,
                    "conditions" => 1 << 10,
                    "cacheKey" => 1 << 11,
                    _ => 0,
                };
                if bit != 0 {
                    if seen & bit != 0 {
                        return Err(ParseError::message(format!(
                            "{key}: duplicate field `{field}`"
                        )));
                    }
                    seen |= bit;
                }
                match field.as_str() {
                    "version" => version = Some(decode_string_node(value)?),
                    "languageName" => entry.language_name = decode_option_string_node(value)?,
                    "linkType" => entry.link_type = decode_option_string_node(value)?,
                    "resolution" => entry.resolution = decode_option_string_node(value)?,
                    "checksum" => entry.checksum = decode_option_string_node(value)?,
                    "conditions" => entry.conditions = decode_option_string_node(value)?,
                    "cacheKey" => entry.cache_key = decode_option_string_node(value)?,
                    "dependencies" => entry.dependencies = decode_option_string_map_node(value)?,
                    "peerDependencies" => {
                        entry.peer_dependencies = decode_option_string_map_node(value)?
                    }
                    "bin" => entry.bin = decode_option_string_map_node(value)?,
                    "dependenciesMeta" => {
                        entry.dependencies_meta = decode_option_meta_map_node(value)?
                    }
                    "peerDependenciesMeta" => {
                        entry.peer_dependencies_meta = decode_option_meta_map_node(value)?
                    }
                    _ => {}
                }
            }
            let Some(version) = version else {
                return Err(ParseError::message(format!(
                    "{key}: missing field `version`"
                )));
            };
            entry.version = version;
            Ok(entry)
        }
        Node::Pending => Err(ParseError::message("recursive alias")),
    }
}
#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::Path};

    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use super::{PARALLEL_PARSE_MIN_BYTES, parse};
    use crate::{
        Lockfile,
        berry::{BerryLockfile, BerryPackage, DependencyMeta, LockfileData, Metadata},
    };

    fn header(version: &str, cache_key: Option<&str>) -> String {
        let mut out = format!("__metadata:\n  version: {version}\n");
        if let Some(cache_key) = cache_key {
            out.push_str(&format!("  cacheKey: {cache_key}\n"));
        }
        out.push('\n');
        out
    }

    fn lockfile(version: &str, cache_key: Option<&str>, body: &str) -> String {
        format!("{}{body}", header(version, cache_key))
    }

    fn parse_data(source: &str) -> LockfileData {
        LockfileData::from_bytes(source.as_bytes()).expect("lockfile parses")
    }

    fn package<'a>(data: &'a LockfileData, key: &str) -> &'a BerryPackage {
        data.packages
            .get(key)
            .unwrap_or_else(|| panic!("missing package {key}"))
    }

    #[test]
    fn parses_repository_berry_fixtures() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cases = [
            (
                "../../examples/with-berry/yarn.lock",
                "10",
                Some("10c0"),
                235usize,
            ),
            ("examples/yarn.lock", "6", Some("8"), 452usize),
            (
                "../../lockfile-tests/fixtures/berry/yarn.lock",
                "6",
                Some("8"),
                385usize,
            ),
            (
                "../../lockfile-tests/fixtures/robust-berry-resolutions/yarn.lock",
                "6",
                Some("8"),
                379usize,
            ),
        ];
        for (relative, version, cache_key, package_count) in cases {
            let bytes = std::fs::read(root.join(relative)).expect("fixture reads");
            let data = LockfileData::from_bytes(&bytes).expect("fixture parses");
            assert_eq!(data.metadata.version, version, "{relative}");
            assert_eq!(data.metadata.cache_key.as_deref(), cache_key, "{relative}");
            assert_eq!(data.packages.len(), package_count, "{relative}");
            let encoded = data.to_string();
            let reparsed = LockfileData::from_bytes(encoded.as_bytes()).expect("round trip");
            assert_eq!(data.metadata, reparsed.metadata, "{relative}");
            assert_eq!(data.packages, reparsed.packages, "{relative}");
            assert_eq!(encoded, reparsed.to_string(), "{relative}");
        }

        let with_berry = std::fs::read(root.join("../../examples/with-berry/yarn.lock")).unwrap();
        let data = LockfileData::from_bytes(&with_berry).unwrap();
        let patch = package(
            &data,
            "typescript@patch:typescript@npm%3A7.1.2#optional!builtin<compat/typescript>",
        );
        assert_eq!(patch.version, "7.1.2");
        assert_eq!(
            patch.resolution,
            "typescript@patch:typescript@npm%3A7.1.2#optional!builtin<compat/\
             typescript>::version=7.1.2&hash=3bafbf"
        );

        let example = std::fs::read(root.join("examples/yarn.lock")).unwrap();
        let lockfile = BerryLockfile::load(&example, None).expect("example loads");
        let dependencies = lockfile
            .all_dependencies("debug@npm:3.2.7")
            .unwrap()
            .expect("debug dependencies");
        assert_eq!(
            dependencies
                .iter()
                .map(|(name, range)| (name.as_str(), range.as_str()))
                .collect::<Vec<_>>(),
            vec![("ms", "^2.1.1")]
        );

        let berry =
            std::fs::read(root.join("../../lockfile-tests/fixtures/berry/yarn.lock")).unwrap();
        let data = LockfileData::from_bytes(&berry).unwrap();
        let workspace = package(&data, "berry-patch@workspace:.");
        assert_eq!(workspace.version, "0.0.0-use.local");
        assert!(
            data.packages.iter().any(|(key, package)| {
                key.starts_with("lodash@patch:lodash@npm%3A4.17.23#./.yarn/patches/")
                    && package.version == "4.17.23"
                    && package
                        .resolution
                        .starts_with("lodash@patch:lodash@npm%3A4.17.23#./.yarn/patches/")
            }),
            "lodash patch entry is parsed"
        );

        let robust = std::fs::read(
            root.join("../../lockfile-tests/fixtures/robust-berry-resolutions/yarn.lock"),
        )
        .unwrap();
        let data = LockfileData::from_bytes(&robust).unwrap();
        let semver = package(&data, "semver@npm:^7.2.1, semver@npm:^7.3.7");
        assert_eq!(semver.version, "7.7.4");
        assert_eq!(
            semver
                .bin
                .as_ref()
                .and_then(|bin| bin.get("semver"))
                .map(String::as_str),
            Some("bin/semver.js")
        );
    }

    #[test]
    fn parses_documents_above_the_parallel_threshold() {
        let mut source = header("8", Some("10c0"));
        let mut index = 0usize;
        while source.len() < 2 * PARALLEL_PARSE_MIN_BYTES {
            source.push_str(&format!(
                "\"pkg-{index}@npm:^1.0.0, pkg-{index}@npm:^1.1.0\":\n  version: 1.1.{index}\n  \
                 resolution: \"pkg-{index}@npm:1.1.{index}\"\n  dependencies:\n    dep-a: \
                 \"npm:^{index}.0.0\"\n    dep-b: npm:~2\n  dependenciesMeta:\n    dep-a:\n      \
                 optional: true\n  checksum: 10c0/{index:08x}\n  languageName: node\n  linkType: \
                 hard\n\n"
            ));
            if index.is_multiple_of(97) {
                source.push_str("# interleaved comment\n\n");
            }
            index += 1;
        }
        let data = parse_data(&source);
        assert_eq!(data.metadata.version, "8");
        assert_eq!(data.metadata.cache_key.as_deref(), Some("10c0"));
        assert_eq!(data.packages.len(), index);
        let middle = package(&data, "pkg-0@npm:^1.0.0, pkg-0@npm:^1.1.0");
        assert_eq!(middle.version, "1.1.0");
        assert_eq!(
            middle
                .dependencies
                .as_ref()
                .and_then(|deps| deps.get("dep-a")),
            Some(&format!("npm:^{}.0.0", 0))
        );
        assert_eq!(
            middle
                .dependencies_meta
                .as_ref()
                .and_then(|meta| meta.get("dep-a")),
            Some(&DependencyMeta {
                optional: Some(true),
                unplugged: None,
                built: None,
            })
        );
        let last_key = format!("pkg-{}@npm:^1.0.0, pkg-{}@npm:^1.1.0", index - 1, index - 1);
        assert_eq!(
            package(&data, &last_key).version,
            format!("1.1.{}", index - 1)
        );

        let encoded = data.to_string();
        let reparsed = LockfileData::from_bytes(encoded.as_bytes()).unwrap();
        assert_eq!(data.metadata, reparsed.metadata);
        assert_eq!(data.packages, reparsed.packages);

        let crlf = source.replace('\n', "\r\n");
        let crlf_data = parse_data(&crlf);
        assert_eq!(data.metadata, crlf_data.metadata);
        assert_eq!(data.packages, crlf_data.packages);

        let additions = "\"edge@npm:^1\":\n  version: 1.0.0\n  resolution: \"edge@npm:1.0.0\"\n  \
                         dependencies: {dep: \"npm:^1\"}\n  dependenciesMeta:\n    dep:\n      \
                         built: true\n  checksum: |-\n    block\n    scalar\n";
        let mut with_edges = source.clone();
        with_edges.push_str(additions);
        let edge_data = parse_data(&with_edges);
        let edge = package(&edge_data, "edge@npm:^1");
        assert_eq!(
            edge.dependencies
                .as_ref()
                .and_then(|deps| deps.get("dep"))
                .map(String::as_str),
            Some("npm:^1")
        );
        assert_eq!(edge.checksum.as_deref(), Some("block\nscalar"));
        assert_eq!(
            edge.dependencies_meta
                .as_ref()
                .and_then(|meta| meta.get("dep")),
            Some(&DependencyMeta {
                optional: None,
                unplugged: None,
                built: Some(true),
            })
        );
    }

    #[test]
    fn typed_scalars_preserve_raw_string_semantics() {
        let source = lockfile(
            "8",
            None,
            "\"a@npm:^1\":\n  version: 1.5\n  resolution: x\n\
             \"b@npm:^1\":\n  version: true\n  resolution: y\n  dependencies:\n    a: null\n    \
             b: 1.5\n    c: true\n    d: ~\n    e: 012\n  checksum:\n\
             \"c@npm:^1\":\n  version: null\n  resolution: z\n  checksum: \"\"\n  \
             dependenciesMeta:\n    dep:\n      optional: True\n      unplugged: FALSE\n      \
             built: true\n\
             \"d@npm:^1\":\n  version:\n  resolution: \"\"\n",
        );
        let data = parse_data(&source);
        assert_eq!(data.metadata.version, "8");
        assert_eq!(data.metadata.cache_key, None);
        assert_eq!(package(&data, "a@npm:^1").version, "1.5");
        let b = package(&data, "b@npm:^1");
        assert_eq!(b.version, "true");
        assert_eq!(
            b.dependencies,
            Some(BTreeMap::from([
                ("a".to_string(), "null".to_string()),
                ("b".to_string(), "1.5".to_string()),
                ("c".to_string(), "true".to_string()),
                ("d".to_string(), "~".to_string()),
                ("e".to_string(), "012".to_string()),
            ]))
        );
        assert_eq!(b.checksum, None);
        let c = package(&data, "c@npm:^1");
        assert_eq!(c.version, "null");
        assert_eq!(c.checksum.as_deref(), Some(""));
        assert_eq!(
            c.dependencies_meta,
            Some(BTreeMap::from([(
                "dep".to_string(),
                DependencyMeta {
                    optional: Some(true),
                    unplugged: Some(false),
                    built: Some(true),
                },
            )]))
        );
        let d = package(&data, "d@npm:^1");
        assert_eq!(d.version, "");
        assert_eq!(d.resolution, "");

        let quoted_bool = lockfile(
            "8",
            Some("10c0"),
            "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  dependenciesMeta:\n    a:\n      \
             optional: \"true\"\n",
        );
        assert!(
            LockfileData::from_bytes(quoted_bool.as_bytes())
                .unwrap_err()
                .to_string()
                .contains("expected a boolean")
        );
        let null_meta = lockfile(
            "8",
            None,
            "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  dependenciesMeta:\n    a: null\n",
        );
        assert!(
            LockfileData::from_bytes(null_meta.as_bytes())
                .unwrap_err()
                .to_string()
                .contains("expected struct DependencyMeta")
        );
    }

    #[test]
    fn quotes_escapes_and_multiline_scalars() {
        let source = lockfile(
            "8",
            Some("10c0"),
            "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  checksum: \
             \"\\0\\a\\b\\t\\n\\v\\f\\r\\e\\ \
             \\\"\\/\\\\\\N\\_\\L\\P\\x41\\u0042\\U00000043\"\n\"b@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: \"héllo 世界 😀\"\n\"c@npm:^1\":\n  version: 'it''s'\n  \
             resolution: x\n  checksum: 'one\n\n    two'\n\"d@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: \"one \n    two\"\n\"e@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: \"one\\ \n    two\"\n\"f@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: \"a\\\n    b\"\n\"g@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: \"a\\\n\n    b\"\n\"h@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: hello\n    world\n\"i@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: one\n\n    two\n\"j@npm:^1\":\n  version: 1.0.0\n  \
             resolution: x\n  checksum: |-\n    hello\n    world\n\"k@npm:^1\":\n  version: \
             1.0.0\n  resolution: x\n  checksum: >\n    one\n      indented\n    \
             two\n\"l@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  checksum: >+\n    a\n\n    \
             b\n\n\n\"m@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  checksum: |\n    x  \n    \
             y\n\"n@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  checksum: |2\n    x\n     y\n",
        );
        let data = parse_data(&source);
        let checksum = |key: &str| {
            package(&data, key)
                .checksum
                .clone()
                .unwrap_or_else(|| panic!("no checksum for {key}"))
        };
        assert_eq!(
            checksum("a@npm:^1"),
            "\0\u{7}\u{8}\t\n\u{b}\u{c}\r\u{1b} \"/\\\u{85}\u{a0}\u{2028}\u{2029}ABC"
        );
        assert_eq!(checksum("b@npm:^1"), "héllo 世界 😀");
        assert_eq!(package(&data, "c@npm:^1").version, "it's");
        assert_eq!(checksum("c@npm:^1"), "one\ntwo");
        assert_eq!(checksum("d@npm:^1"), "one two");
        assert_eq!(checksum("e@npm:^1"), "one  two");
        assert_eq!(checksum("f@npm:^1"), "ab");
        assert_eq!(checksum("g@npm:^1"), "a\nb");
        assert_eq!(checksum("h@npm:^1"), "hello world");
        assert_eq!(checksum("i@npm:^1"), "one\ntwo");
        assert_eq!(checksum("j@npm:^1"), "hello\nworld");
        assert_eq!(checksum("k@npm:^1"), "one\n  indented\ntwo\n");
        assert_eq!(checksum("l@npm:^1"), "a\nb\n\n\n");
        assert_eq!(checksum("m@npm:^1"), "x  \ny\n");
        assert_eq!(checksum("n@npm:^1"), "x\n y\n");
    }

    #[test]
    fn yaml_edge_forms_and_unknown_fields() {
        let nested_flow = "__metadata:\n  version: 8\n\n\"a@npm:^1\": {version: 1.0.0, \
                           resolution: x, dependencies: {a: b, c: {d: e}}}\n";
        assert!(
            LockfileData::from_bytes(nested_flow.as_bytes()).is_err(),
            "nested map in dependencies is not a string map"
        );
        let flow = "__metadata:\n  version: 8\n\n\"a@npm:^1\": {version: 1.0.0, resolution: x}\n";
        let data = parse_data(flow);
        assert_eq!(package(&data, "a@npm:^1").version, "1.0.0");
        let flow = "__metadata:\n  version: 8\n\n\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \
                    x\n  dependencies: { # comment\n    a: b, # comment\n    c: d,\n  }\n";
        let data = parse_data(flow);
        assert_eq!(
            package(&data, "a@npm:^1").dependencies,
            Some(BTreeMap::from([
                ("a".to_string(), "b".to_string()),
                ("c".to_string(), "d".to_string()),
            ]))
        );

        let root_flow =
            "{\n  __metadata: {version: 8},\n  \"a@npm:^1\": {version: 1.0.0, resolution: x}\n}\n";
        let data = parse_data(root_flow);
        assert_eq!(package(&data, "a@npm:^1").resolution, "x");

        let edge = lockfile(
            "8",
            Some("10c0"),
            "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  future:\n    a: [1, 2, {b: c}]\n    \
             d: |-\n      hello\n      world\n    e:\n      - f: g\n        h: i\n      - 'j'\n    \
             ? [k, l]\n    : m\n  dependencies:\n    a: b\n  dependenciesMeta:\n    a:\n      \
             optional: true\n      future: [1, 2]\n\
             ? \"b@npm:^1\"\n: version: 1.0.0\n  resolution: y\n\
             \"c@npm:^1\":\n  version: 1.0.0\n  resolution: z\n  futureField: value # comment\n",
        );
        let data = parse_data(&edge);
        let a = package(&data, "a@npm:^1");
        assert_eq!(
            a.dependencies
                .as_ref()
                .and_then(|deps| deps.get("a"))
                .map(String::as_str),
            Some("b")
        );
        assert_eq!(package(&data, "b@npm:^1").resolution, "y");
        assert_eq!(package(&data, "c@npm:^1").resolution, "z");

        let long_key = "k".repeat(1100);
        let explicit = format!(
            "__metadata:\n  version: 8\n? \"{long_key}\"\n:\n  version: 1.0.0\n  resolution: x\n"
        );
        let data = parse_data(&explicit);
        assert_eq!(package(&data, &long_key).version, "1.0.0");

        let anchored = lockfile(
            "8",
            None,
            "\"a@npm:^1\":\n  version: &v 1.0.0\n  resolution: &r x\n  dependencies: &deps\n    \
             a: b\n  dependenciesMeta: &meta\n    react:\n      optional: true\n  checksum: *r\n  \
             conditions: *v\n\"b@npm:^1\":\n  version: 1.0.0\n  resolution: y\n  dependencies: \
             *deps\n  peerDependencies: *deps\n  peerDependenciesMeta: *meta\n  checksum: \
             &redefine one\n  conditions: *redefine\n  languageName: &redefine two\n  linkType: \
             *redefine\n",
        );
        let data = parse_data(&anchored);
        let a = package(&data, "a@npm:^1");
        assert_eq!(a.checksum.as_deref(), Some("x"));
        assert_eq!(a.conditions.as_deref(), Some("1.0.0"));
        assert_eq!(
            a.dependencies,
            Some(BTreeMap::from([("a".into(), "b".into())]))
        );
        let b = package(&data, "b@npm:^1");
        assert_eq!(b.dependencies, a.dependencies);
        assert_eq!(b.peer_dependencies, a.dependencies);
        assert_eq!(b.peer_dependencies_meta, a.dependencies_meta);
        assert_eq!(b.language_name.as_deref(), Some("two"));
        assert_eq!(b.link_type.as_deref(), Some("two"));
        assert_eq!(b.checksum.as_deref(), Some("one"));
        assert_eq!(b.conditions.as_deref(), Some("one"));

        let tagged = lockfile(
            "8",
            None,
            "\"a@npm:^1\":\n  version: !!str 1.0.0\n  resolution: x\n  checksum: !!str 123\n  \
             conditions: !custom abc\n  dependenciesMeta:\n    a:\n      optional: !!bool true\n",
        );
        let data = parse_data(&tagged);
        let a = package(&data, "a@npm:^1");
        assert_eq!(a.checksum.as_deref(), Some("123"));
        assert_eq!(a.conditions.as_deref(), Some("abc"));
        assert_eq!(
            a.dependencies_meta.as_ref().unwrap()["a"].optional,
            Some(true)
        );

        let formatted = lockfile(
            "8",
            Some("10c0"),
            "\"a@npm:^1\":\n    version: 1.0.0 # inline\n    resolution: x   \n    dependencies: \
             {}\n",
        );
        let crlf = formatted.replace('\n', "\r\n");
        assert_eq!(parse_data(&formatted).packages, parse_data(&crlf).packages);
        assert_eq!(parse_data(&formatted).metadata, parse_data(&crlf).metadata);
        let spaced = format!("--- # start\n{formatted}... # end\n");
        assert_eq!(
            parse_data(&formatted).packages,
            parse_data(&spaced).packages
        );
    }

    #[test]
    fn metadata_and_cache_key_errors_are_preserved() {
        let missing_metadata = "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n";
        assert_eq!(
            lockfile_data_error(missing_metadata),
            "Unable to parse yaml: Lockfile missing __metadata entry."
        );
        let missing_resolution = "__metadata:\n  version: 8\n\n\"a@npm:^1\":\n  version: 1.0.0\n";
        assert_eq!(
            lockfile_data_error(missing_resolution),
            "Unable to parse yaml: Missing resolution for entry a@npm:^1."
        );
        let cache_key_in_package = "__metadata:\n  version: 8\n\n\"a@npm:^1\":\n  version: \
                                    1.0.0\n  resolution: x\n  cacheKey: 8\n";
        assert_eq!(
            lockfile_data_error(cache_key_in_package),
            "Unable to parse yaml: Multiple entry a@npm:^1 has fields that should only appear in \
             metadata."
        );
        let missing_version = "__metadata:\n  version: 8\n\n\"a@npm:^1\":\n  resolution: x\n";
        assert!(lockfile_data_error(missing_version).contains("missing field `version`"));
        let duplicate_field = lockfile(
            "8",
            None,
            "\"a@npm:^1\":\n  version: 1.0.0\n  version: 2.0.0\n  resolution: x\n",
        );
        assert!(lockfile_data_error(&duplicate_field).contains("duplicate field `version`"));
        let duplicate_meta = lockfile(
            "8",
            None,
            "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  dependenciesMeta:\n    a:\n      \
             optional: true\n      optional: false\n",
        );
        assert!(lockfile_data_error(&duplicate_meta).contains("duplicate field `optional`"));
    }

    fn lockfile_data_error(source: &str) -> String {
        LockfileData::from_bytes(source.as_bytes())
            .expect_err("source must fail")
            .to_string()
    }

    #[test]
    fn malformed_yaml_is_rejected_with_diagnostics() {
        let cases: Vec<(String, &str)> = vec![
            (
                "__metadata:\n  version: 8\n\n\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \
                 x\n---\n"
                    .to_string(),
                "more than one document",
            ),
            (
                lockfile(
                    "8",
                    None,
                    "\"a@npm:^1\":\n  version: \"\\q\"\n  resolution: x\n",
                ),
                "found unknown escape character",
            ),
            (
                lockfile(
                    "8",
                    None,
                    "\"a@npm:^1\":\n  version: \"\\uD83D\\uDE00\"\n  resolution: x\n",
                ),
                "found invalid Unicode character escape code",
            ),
            (
                lockfile(
                    "8",
                    None,
                    "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  future: *missing\n",
                ),
                "unknown anchor",
            ),
            (
                "__metadata:\n\tversion: 8\n".to_string(),
                "found character that cannot start any token",
            ),
            (
                lockfile(
                    "8",
                    None,
                    "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  dependencies: {a: b\n",
                ),
                "did not find expected '}'",
            ),
            (
                lockfile(
                    "8",
                    None,
                    "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  checksum: |x\n    a\n",
                ),
                "invalid block scalar header",
            ),
            (
                "null\n".to_string(),
                "invalid type: unit value, expected a map",
            ),
            ("[]\n".to_string(), "invalid type: sequence, expected a map"),
            (
                "__metadata:\n  version: 8\n\n\"a@npm:^1\":\n  version: 1.5\n  resolution: x\n"
                    .to_string(),
                "",
            ),
        ];
        for (source, expected) in &cases {
            let result = LockfileData::from_bytes(source.as_bytes());
            if expected.is_empty() {
                assert!(result.is_ok(), "{source:?}");
                continue;
            }
            let error = result.expect_err(source).to_string();
            assert!(error.contains(expected), "{error:?} missing {expected:?}");
        }
        let invalid_utf8 = LockfileData::from_bytes(b"\xff\xfe");
        assert!(
            invalid_utf8
                .expect_err("invalid utf-8 fails")
                .to_string()
                .contains("invalid utf-8")
        );
    }

    #[test]
    fn parses_root_flow_mapping_after_document_marker() {
        let source = "--- {__metadata: {version: 8}, \"a@npm:^1\": {version: 1.0.0, resolution: \
                      \"a@npm:1.0.0\"}}\n";
        let data = parse_data(source);
        assert_eq!(data.metadata.version, "8");
        let pkg = package(&data, "a@npm:^1");
        assert_eq!(pkg.version, "1.0.0");
        assert_eq!(pkg.resolution, "a@npm:1.0.0");
    }

    #[test]
    fn parses_explicit_key_as_first_root_entry() {
        let source =
            "? __metadata\n:\n  version: 8\n\n\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n";
        let data = parse_data(source);
        assert_eq!(data.metadata.version, "8");
        assert_eq!(package(&data, "a@npm:^1").resolution, "x");
    }

    #[test]
    fn root_property_only_lines_are_depth_bounded() {
        let mut source = String::new();
        for _ in 0..10_000 {
            source.push_str("&a\n");
        }
        source.push_str("__metadata:\n  version: 8\n");
        let (error, elapsed) = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || {
                let start = std::time::Instant::now();
                let error = LockfileData::from_bytes(source.as_bytes())
                    .expect_err("property chain exceeds recursion limit");
                (error.to_string(), start.elapsed())
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(error.contains("recursion limit exceeded"), "{error}");
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "property validation took {elapsed:?}"
        );
    }

    #[test]
    fn parses_root_properties_before_unindented_block_mapping() {
        for prefix in ["&root\n", "&root __metadata:\n", "!!map\n"] {
            let source = if prefix.ends_with('\n') && !prefix.contains("__metadata") {
                format!(
                    "{prefix}__metadata:\n  version: 8\n\n\"a@npm:^1\":\n  version: 1.0.0\n  \
                     resolution: x\n"
                )
            } else {
                format!(
                    "{prefix}  version: 8\n\n\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n"
                )
            };
            let data = parse_data(&source);
            assert_eq!(data.metadata.version, "8", "{prefix:?}");
            assert_eq!(package(&data, "a@npm:^1").resolution, "x", "{prefix:?}");
        }
    }

    #[test]
    fn parses_property_prefixed_flow_root_mapping() {
        for source in [
            "&root {__metadata: {version: 8}, \"a@npm:^1\": {version: 1.0.0, resolution: x}}\n",
            "!!map {__metadata: {version: 8}, \"a@npm:^1\": {version: 1.0.0, resolution: x}}\n",
        ] {
            let data = parse_data(source);
            assert_eq!(data.metadata.version, "8", "{source}");
            assert_eq!(package(&data, "a@npm:^1").resolution, "x", "{source}");
        }
    }

    #[test]
    fn preserves_anchor_on_first_root_mapping_key() {
        let source = lockfile(
            "8",
            None,
            "&meta __metadata:\n  version: 8\n\n\"a@npm:^1\":\n  version: 1.0.0\n  resolution: \
             x\n  future: *meta\n",
        );
        let data = parse_data(&source);
        assert_eq!(data.metadata.version, "8");
        assert_eq!(package(&data, "a@npm:^1").resolution, "x");
    }

    #[test]
    fn parses_compact_nested_sequences_in_ignored_fields() {
        let source =
            lockfile(
                "8",
                None,
                "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  future:\n    - - a\n      - \
                 b\n    - c\n",
            );
        let data = parse_data(&source);
        assert_eq!(package(&data, "a@npm:^1").version, "1.0.0");
    }

    #[test]
    fn preserves_whitespace_only_block_scalar_lines() {
        let source = lockfile(
            "8",
            None,
            "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  checksum: |-\n    a\n      \n    \
             b\n",
        );
        let data = parse_data(&source);
        assert_eq!(
            package(&data, "a@npm:^1").checksum.as_deref(),
            Some("a\n  \nb")
        );
    }

    #[test]
    fn quoted_flow_scalars_on_one_line_are_linear() {
        const SCALARS: usize = 40_000;
        let mut flow = String::new();
        for index in 0..SCALARS {
            if index > 0 {
                flow.push(',');
            }
            if index.is_multiple_of(2) {
                flow.push_str("\"a\"");
            } else {
                flow.push_str("'b'");
            }
        }
        let source = lockfile(
            "8",
            Some("10c0"),
            &format!("\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  future: [{flow}]\n"),
        );
        let start = std::time::Instant::now();
        let data = parse_data(&source);
        let elapsed = start.elapsed();
        assert_eq!(package(&data, "a@npm:^1").version, "1.0.0");
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "flow scalar parsing took {elapsed:?}"
        );
    }

    #[test]
    fn deep_nesting_and_alias_expansion_are_bounded() {
        let deep_flow = format!(
            "{}{}1{}\n",
            lockfile(
                "8",
                None,
                "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  future: "
            ),
            "[".repeat(300),
            "]".repeat(300)
        );
        let deep_block = {
            let mut source = lockfile(
                "8",
                None,
                "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n",
            );
            source.push_str("  future:\n");
            for depth in 0..200 {
                source.push_str(&format!("{}k{depth}:\n", "  ".repeat(depth + 2)));
            }
            source.push_str(&format!("{}value\n", "  ".repeat(202)));
            source
        };
        let alias_bomb = {
            let mut source = lockfile(
                "8",
                None,
                "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  a: &a [1, 2]\n",
            );
            for level in 1..20u8 {
                let previous = if level == 1 {
                    "a".to_string()
                } else {
                    format!("l{}", level - 1)
                };
                let current = format!("l{level}");
                source.push_str(&format!(
                    "  {current}: &{current} [*{previous}, *{previous}]\n"
                ));
            }
            source.push_str("  last: *l19\n");
            source
        };
        let run_in_small_stack = |source: String| {
            std::thread::Builder::new()
                .stack_size(1024 * 1024)
                .spawn(move || LockfileData::from_bytes(source.as_bytes()).is_err())
                .unwrap()
                .join()
                .unwrap()
        };
        assert!(run_in_small_stack(deep_flow));
        assert!(run_in_small_stack(deep_block));
        let alias_error = LockfileData::from_bytes(alias_bomb.as_bytes())
            .expect_err("alias bomb exceeds repetition budget")
            .to_string();
        assert!(
            alias_error.contains("repetition limit exceeded")
                || alias_error.contains("recursion limit exceeded"),
            "{alias_error}"
        );
    }

    #[test]
    fn alias_expansion_budget_counts_copied_bytes() {
        let scalar = "x".repeat(1024 * 1024);
        let mut source = lockfile(
            "8",
            Some("10c0"),
            "\"a@npm:^1\":\n  version: 1.0.0\n  resolution: x\n  future:\n    anchor: &big ",
        );
        source.push_str(&format!("\"{scalar}\"\n    refs: ["));
        for index in 0..1024 {
            if index > 0 {
                source.push(',');
            }
            source.push_str("*big");
        }
        source.push_str("]\n");
        let start = std::time::Instant::now();
        let error = LockfileData::from_bytes(source.as_bytes())
            .expect_err("alias expansion exceeds budget");
        let elapsed = start.elapsed();
        assert!(
            error.to_string().contains("repetition limit exceeded"),
            "{error}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "alias expansion took {elapsed:?}"
        );
    }

    #[derive(Clone, Debug)]
    struct ScalarSpec {
        value: String,
        quote: u8,
    }

    fn plain_scalar_safe(value: &str) -> bool {
        if value.is_empty() || value.trim() != value {
            return false;
        }
        if value.contains(": ") || value.ends_with(':') || value.contains(" #") {
            return false;
        }
        match value.as_bytes()[0] {
            b'!' | b'&' | b'*' | b'|' | b'>' | b'%' | b'@' | b'`' | b'\'' | b'"' | b'{' | b'}'
            | b'[' | b']' | b',' | b'#' => return false,
            b'-' | b'?' | b':'
                if value.len() == 1 || matches!(value.as_bytes()[1], b' ' | b'\t') =>
            {
                return false;
            }
            _ => {}
        }
        true
    }

    fn scalar_spec() -> impl Strategy<Value = ScalarSpec> {
        (
            prop::sample::select(vec![
                "1.0.0",
                "2.0.0-rc.1",
                "1.5",
                "true",
                "abc",
                "abc#def",
                "x:y",
                "012",
                "~16",
                "*",
            ]),
            0u8..3,
        )
            .prop_map(|(value, quote)| ScalarSpec {
                value: value.to_string(),
                quote,
            })
    }

    fn cache_scalar_spec() -> impl Strategy<Value = ScalarSpec> {
        (
            prop::sample::select(vec!["10c0", "8", "abc", "1.5", "true"]),
            0u8..3,
        )
            .prop_map(|(value, quote)| ScalarSpec {
                value: value.to_string(),
                quote,
            })
    }

    fn render_scalar(spec: &ScalarSpec) -> String {
        match spec.quote {
            0 => format!(
                "\"{}\"",
                spec.value.replace('\\', "\\\\").replace('"', "\\\"")
            ),
            1 => format!("'{}'", spec.value.replace('\'', "''")),
            _ if plain_scalar_safe(&spec.value) => spec.value.clone(),
            _ => format!("\"{}\"", spec.value),
        }
    }

    #[derive(Clone, Debug)]
    struct MetaSpec {
        optional: Option<bool>,
        unplugged: Option<bool>,
        built: Option<bool>,
        unknown: bool,
    }

    fn meta_spec() -> impl Strategy<Value = MetaSpec> {
        (
            prop::option::of(any::<bool>()),
            prop::option::of(any::<bool>()),
            prop::option::of(any::<bool>()),
            any::<bool>(),
        )
            .prop_filter(
                "meta maps with no fields serialize as empty",
                |(optional, unplugged, built, _)| {
                    optional.is_some() || unplugged.is_some() || built.is_some()
                },
            )
            .prop_map(|(optional, unplugged, built, unknown)| MetaSpec {
                optional,
                unplugged,
                built,
                unknown,
            })
    }

    #[derive(Clone, Debug)]
    struct EntrySpec {
        variant: u8,
        version: ScalarSpec,
        dependencies: Option<Vec<ScalarSpec>>,
        peer_dependencies: Option<Vec<ScalarSpec>>,
        meta: Option<Vec<MetaSpec>>,
        bin: Option<Vec<ScalarSpec>>,
        checksum: Option<ScalarSpec>,
        conditions: Option<ScalarSpec>,
        language_name: Option<ScalarSpec>,
        link_type: Option<ScalarSpec>,
        unknown: bool,
        explicit: bool,
    }

    fn entries_spec() -> impl Strategy<Value = Vec<EntrySpec>> {
        prop::collection::vec(
            (
                0u8..4,
                scalar_spec(),
                prop::option::of(prop::collection::vec(scalar_spec(), 1..3)),
                prop::option::of(prop::collection::vec(scalar_spec(), 1..3)),
                prop::option::of(prop::collection::vec(meta_spec(), 1..3)),
                prop::option::of(prop::collection::vec(scalar_spec(), 1..2)),
                prop::option::of(scalar_spec()),
                prop::option::of(scalar_spec()),
                prop::option::of(scalar_spec()),
                prop::option::of(scalar_spec()),
                any::<bool>(),
                any::<bool>(),
            )
                .prop_map(
                    |(
                        variant,
                        version,
                        dependencies,
                        peer_dependencies,
                        meta,
                        bin,
                        checksum,
                        conditions,
                        language_name,
                        link_type,
                        unknown,
                        explicit,
                    )| EntrySpec {
                        variant,
                        version,
                        dependencies,
                        peer_dependencies,
                        meta,
                        bin,
                        checksum,
                        conditions,
                        language_name,
                        link_type,
                        unknown,
                        explicit,
                    },
                ),
            0..5,
        )
    }

    struct RenderedDoc {
        source: String,
        expected: LockfileData,
    }

    fn render_doc(
        version: &str,
        cache_key: Option<&ScalarSpec>,
        entries: Vec<EntrySpec>,
        crlf: bool,
        comments: bool,
        indent: usize,
    ) -> RenderedDoc {
        let pad = |level: usize| " ".repeat(indent * level);
        let mut source = String::new();
        if comments {
            source.push_str("# generated lockfile\n\n");
        }
        source.push_str("__metadata:\n");
        source.push_str(&format!("{}version: {version}\n", pad(1)));
        let expected_cache_key = if let Some(spec) = cache_key {
            if comments {
                source.push_str(&format!(
                    "{}cacheKey: {} # metadata\n",
                    pad(1),
                    render_scalar(spec)
                ));
            } else {
                source.push_str(&format!("{}cacheKey: {}\n", pad(1), render_scalar(spec)));
            }
            Some(spec.value.clone())
        } else {
            None
        };
        let mut expected_packages = BTreeMap::new();
        for (index, entry) in entries.into_iter().enumerate() {
            let key = format!("pkg-{index}@npm:^1.0.{}", entry.variant);
            let resolution = format!("pkg-{index}@npm:1.0.{}", entry.variant);
            source.push('\n');
            if entry.explicit {
                source.push_str(&format!("? \"{key}\"\n:\n"));
            } else {
                source.push_str(&format!("\"{key}\":\n"));
            }
            source.push_str(&format!(
                "{}version: {}\n",
                pad(1),
                render_scalar(&entry.version)
            ));
            source.push_str(&format!("{}resolution: \"{resolution}\"\n", pad(1)));
            let render_map =
                |source: &mut String, field: &str, specs: Option<Vec<ScalarSpec>>| match specs {
                    None => None,
                    Some(specs) if specs.is_empty() => {
                        source.push_str(&format!("{}{field}: {{}}\n", pad(1)));
                        Some(BTreeMap::new())
                    }
                    Some(specs) => {
                        source.push_str(&format!("{}{field}:\n", pad(1)));
                        let mut map = BTreeMap::new();
                        for (dep_index, spec) in specs.into_iter().enumerate() {
                            let dep = format!("dep-{dep_index}");
                            source.push_str(&format!(
                                "{}{}: {}\n",
                                pad(2),
                                dep,
                                render_scalar(&spec)
                            ));
                            map.insert(dep, spec.value);
                        }
                        Some(map)
                    }
                };
            let dependencies = render_map(&mut source, "dependencies", entry.dependencies);
            let peer_dependencies =
                render_map(&mut source, "peerDependencies", entry.peer_dependencies);
            let bin = render_map(&mut source, "bin", entry.bin);
            let meta = match entry.meta {
                None => None,
                Some(meta) if meta.is_empty() => {
                    source.push_str(&format!("{}dependenciesMeta: {{}}\n", pad(1)));
                    Some(BTreeMap::new())
                }
                Some(meta) => {
                    source.push_str(&format!("{}dependenciesMeta:\n", pad(1)));
                    let mut map = BTreeMap::new();
                    for (meta_index, spec) in meta.into_iter().enumerate() {
                        let dep = format!("dep-{meta_index}");
                        source.push_str(&format!("{}{dep}:\n", pad(2)));
                        if let Some(value) = spec.optional {
                            source.push_str(&format!("{}optional: {value}\n", pad(3)));
                        }
                        if let Some(value) = spec.unplugged {
                            source.push_str(&format!("{}unplugged: {value}\n", pad(3)));
                        }
                        if let Some(value) = spec.built {
                            source.push_str(&format!("{}built: {value}\n", pad(3)));
                        }
                        if spec.unknown {
                            source.push_str(&format!("{}future: 1\n", pad(3)));
                        }
                        map.insert(
                            dep,
                            DependencyMeta {
                                optional: spec.optional,
                                unplugged: spec.unplugged,
                                built: spec.built,
                            },
                        );
                    }
                    Some(map)
                }
            };
            let optional_string =
                |source: &mut String, field: &str, spec: Option<ScalarSpec>| -> Option<String> {
                    let spec = spec?;
                    source.push_str(&format!("{}{field}: {}\n", pad(1), render_scalar(&spec)));
                    Some(spec.value)
                };
            let checksum = optional_string(&mut source, "checksum", entry.checksum);
            let conditions = optional_string(&mut source, "conditions", entry.conditions);
            let language_name = optional_string(&mut source, "languageName", entry.language_name);
            let link_type = optional_string(&mut source, "linkType", entry.link_type);
            if entry.unknown {
                source.push_str(&format!("{}futureField: value\n", pad(1)));
                source.push_str(&format!("{}futureMap:\n", pad(1)));
                source.push_str(&format!("{}a: [1, 2, {{b: c}}]\n", pad(2)));
                source.push_str(&format!("{}d: |-\n", pad(2)));
                source.push_str(&format!("{}text\n", pad(3)));
            }
            expected_packages.insert(
                key,
                BerryPackage {
                    version: entry.version.value,
                    language_name,
                    dependencies,
                    peer_dependencies,
                    dependencies_meta: meta,
                    peer_dependencies_meta: None,
                    bin,
                    link_type,
                    resolution,
                    checksum,
                    conditions,
                },
            );
        }
        if crlf {
            source = source.replace('\n', "\r\n");
        }
        RenderedDoc {
            source,
            expected: LockfileData {
                metadata: Metadata {
                    version: version.to_string(),
                    cache_key: expected_cache_key,
                },
                packages: expected_packages,
            },
        }
    }

    proptest! {
        #[test]
        fn generated_berry_lockfiles_match_expected_model(
            version in prop::sample::select(vec!["8", "6", "10"]),
            cache_key in prop::option::of(cache_scalar_spec()),
            entries in entries_spec(),
            crlf in any::<bool>(),
            comments in any::<bool>(),
            indent in prop::sample::select(vec![2usize, 4]),
        ) {
            let rendered = render_doc(version, cache_key.as_ref(), entries, crlf, comments, indent);
            let parsed = LockfileData::from_bytes(rendered.source.as_bytes())
                .map_err(|error| TestCaseError::fail(format!("{error}\n---\n{}", rendered.source)))?;
            prop_assert_eq!(&parsed.metadata, &rendered.expected.metadata);
            prop_assert_eq!(&parsed.packages, &rendered.expected.packages);
            let encoded = parsed.to_string();
            let reparsed = LockfileData::from_bytes(encoded.as_bytes())
                .map_err(|error| TestCaseError::fail(format!("{error}\n---\n{encoded}")))?;
            prop_assert_eq!(&reparsed.metadata, &rendered.expected.metadata);
            prop_assert_eq!(&reparsed.packages, &rendered.expected.packages);
            let entries = parse(&rendered.source).map_err(|error| TestCaseError::fail(error.to_string()))?;
            prop_assert_eq!(entries.len(), rendered.expected.packages.len() + 1);
        }

        #[test]
        fn arbitrary_yaml_never_panics(
            input in prop::collection::vec(
                prop::sample::select(b" #:-\\n\\r\\t[]{}|>&*!@?,.abcxyz0123456789".to_vec()),
                0..80,
            ),
        ) {
            let source = String::from_utf8(input).expect("ascii");
            if let Ok(data) = LockfileData::from_bytes(source.as_bytes()) {
                let _ = data.to_string();
            }
        }
    }
}
