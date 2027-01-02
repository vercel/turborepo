use std::{borrow::Cow, collections::HashMap};

pub(super) const NO_TAG: u32 = u32::MAX;
const MAX_DEPTH: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScalarStyle {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
    Folded,
}

#[derive(Debug, Clone)]
pub(super) enum Event<'a> {
    Scalar(Cow<'a, str>, ScalarStyle, u32),
    SequenceStart(u32),
    SequenceEnd,
    MappingStart(u32),
    MappingEnd,
    Alias(usize),
}

#[derive(Debug)]
pub(super) struct Document<'a> {
    pub(super) events: Vec<Event<'a>>,
    pub(super) tags: Vec<&'a str>,
}

type PResult<T> = Result<T, String>;

fn syntax(detail: impl Into<String>) -> String {
    detail.into()
}

#[derive(Clone, Copy)]
struct Line {
    line_start: usize,
    indent: usize,
    start: usize,
    end: usize,
    next: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    BlockValue,
    BlockKey,
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    pending: Option<Line>,
    events: Vec<Event<'a>>,
    tags: Vec<&'a str>,
    anchors: HashMap<&'a str, usize>,
    depth: usize,
}

pub(super) fn parse_documents(text: &str) -> PResult<Vec<Document<'_>>> {
    let pos = if text.as_bytes().starts_with(&[0xef, 0xbb, 0xbf]) {
        3
    } else {
        0
    };
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos,
        pending: None,
        events: Vec::with_capacity(text.len() / 8),
        tags: Vec::new(),
        anchors: HashMap::new(),
        depth: 0,
    };
    parser.parse_stream()
}

pub(super) fn parse_document_at(
    text: &str,
    start: usize,
) -> PResult<Option<(Document<'_>, usize)>> {
    let start = if start == 0 && text.as_bytes().starts_with(&[0xef, 0xbb, 0xbf]) {
        3
    } else {
        start
    };
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos: start,
        pending: None,
        events: Vec::with_capacity((text.len().saturating_sub(start).min(32 * 1024) / 8).max(16)),
        tags: Vec::new(),
        anchors: HashMap::new(),
        depth: 0,
    };
    let Some(doc) = parser.parse_next_document()? else {
        return Ok(None);
    };
    let next = parser.pending.map_or(parser.pos, |line| line.line_start);
    Ok(Some((doc, next)))
}

pub(super) fn has_remaining_document(text: &str, start: usize) -> bool {
    let bytes = text.as_bytes();
    let mut pos = start;
    while pos < bytes.len() {
        let (end, next, _) = line_bounds(bytes, pos);
        let line = &text[pos..end];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let content = &line[indent..];
        if content.is_empty() || content.starts_with('#') {
            pos = next;
            continue;
        }
        if indent == 0 && content.starts_with('%') {
            pos = next;
            continue;
        }
        return true;
    }
    false
}

pub(super) fn split_top_level_fragments(text: &str) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    let mut first_key: Option<usize> = None;
    while pos < bytes.len() {
        let (end, next, _) = line_bounds(bytes, pos);
        let line = &text[pos..end];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let content = &line[indent..];
        if content.is_empty() || content.starts_with('#') {
            pos = next;
            continue;
        }
        if indent == 0 && content.starts_with('%') {
            return None;
        }
        if indent == 0 && is_doc_start(content) {
            let mut p = 3usize;
            while p < content.len() && matches!(content.as_bytes()[p], b' ' | b'\t') {
                p += 1;
            }
            if p < content.len() && content.as_bytes()[p] != b'#' {
                return None;
            }
            pos = next;
            continue;
        }
        if indent != 0 {
            return None;
        }
        let first = *content.as_bytes().first()?;
        if !(first.is_ascii_alphanumeric() || first == b'_') {
            return None;
        }
        find_mapping_key(content)?;
        first_key = Some(pos);
        break;
    }
    let start = first_key?;
    let mut fragments = Vec::new();
    let mut current = start;
    pos = start;
    let mut first_line = true;
    while pos < bytes.len() {
        let (end, next, _) = line_bounds(bytes, pos);
        let line = &text[pos..end];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let content = &line[indent..];
        if content.is_empty() || content.starts_with('#') {
            pos = next;
            continue;
        }
        if indent == 0 {
            if content.starts_with('%') || is_doc_marker(content) {
                return None;
            }
            let first = *content.as_bytes().first()?;
            if first.is_ascii_alphanumeric() || first == b'_' {
                if !first_line {
                    find_mapping_key(content)?;
                    fragments.push(&text[current..pos]);
                    current = pos;
                } else {
                    first_line = false;
                }
            } else if is_seq_item(content) {
                if first_line {
                    return None;
                }
            } else {
                return None;
            }
        }
        pos = next;
    }
    fragments.push(&text[current..]);
    Some(fragments)
}

pub(super) fn split_section_chunks(fragment: &str, chunk_count: usize) -> Option<Vec<String>> {
    if chunk_count < 2 {
        return None;
    }
    let bytes = fragment.as_bytes();
    let header_end_rel = memchr::memchr(b'\n', bytes)?;
    let header_end = header_end_rel + 1;
    let header = &fragment[..header_end];
    let header_line = header.trim_end();
    if !matches!(header_line, "importers:" | "packages:" | "snapshots:") {
        return None;
    }
    let mut starts = Vec::new();
    let mut pos = header_end;
    while pos < bytes.len() {
        let (end, next, _) = line_bounds(bytes, pos);
        let line = &fragment[pos..end];
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let content = &line[indent..];
        if content.is_empty() || content.starts_with('#') {
            pos = next;
            continue;
        }
        if indent < 2 {
            return None;
        }
        if indent == 2 {
            let b = *content.as_bytes().first()?;
            match b {
                b'?' if content.as_bytes().get(1) == Some(&b' ') => starts.push(pos),
                b':' => {
                    if starts.is_empty() {
                        return None;
                    }
                }
                c if c.is_ascii_alphanumeric()
                    || matches!(c, b'_' | b'\'' | b'"' | b'@' | b'.' | b'/') =>
                {
                    starts.push(pos)
                }
                _ => return None,
            }
        } else if starts.is_empty() {
            return None;
        }
        pos = next;
    }
    if starts.len() < chunk_count * 2 {
        return None;
    }
    let target_bytes = fragment.len() / chunk_count;
    let mut bounds = vec![starts[0]];
    let mut begin = starts[0];
    for &start in &starts[1..] {
        if start - begin >= target_bytes {
            bounds.push(start);
            begin = start;
        }
    }
    bounds.push(fragment.len());
    let mut chunks = Vec::with_capacity(bounds.len().saturating_sub(1));
    for window in bounds.windows(2) {
        let mut chunk = String::with_capacity(header.len() + (window[1] - window[0]));
        chunk.push_str(header);
        chunk.push_str(&fragment[window[0]..window[1]]);
        chunks.push(chunk);
    }
    Some(chunks)
}

fn line_bounds(bytes: &[u8], start: usize) -> (usize, usize, bool) {
    let Some(rel) = memchr::memchr2(b'\n', b'\r', &bytes[start..]) else {
        return (bytes.len(), bytes.len(), false);
    };
    let at = start + rel;
    match bytes[at] {
        b'\n' => (at, at + 1, true),
        b'\r' => {
            if bytes.get(at + 1) == Some(&b'\n') {
                (at, at + 2, true)
            } else {
                (at, at + 1, true)
            }
        }
        _ => unreachable!(),
    }
}

fn is_doc_start(content: &str) -> bool {
    content == "---" || content.starts_with("--- ") || content.starts_with("---\t")
}

fn is_doc_end(content: &str) -> bool {
    content == "..." || content.starts_with("... ") || content.starts_with("...\t")
}

fn is_doc_marker(content: &str) -> bool {
    is_doc_start(content) || is_doc_end(content)
}

fn is_seq_item(content: &str) -> bool {
    content == "-" || content.starts_with("- ") || content.starts_with("-\t")
}

fn is_explicit_key(content: &str) -> bool {
    content == "?" || content.starts_with("? ") || content.starts_with("?\t")
}

fn is_explicit_value(content: &str) -> bool {
    content == ":" || content.starts_with(": ") || content.starts_with(":\t")
}

impl<'a> Parser<'a> {
    fn peek_line(&mut self) -> PResult<Option<Line>> {
        if let Some(line) = self.pending {
            return Ok(Some(line));
        }
        loop {
            if self.pos >= self.bytes.len() {
                return Ok(None);
            }
            let line_start = self.pos;
            let (end, next, _) = line_bounds(self.bytes, line_start);
            let mut indent = 0usize;
            while line_start + indent < end && self.bytes[line_start + indent] == b' ' {
                indent += 1;
            }
            if line_start + indent < end && self.bytes[line_start + indent] == b'\t' {
                return Err(syntax(format!(
                    "tab indentation at line starting at byte {line_start}"
                )));
            }
            let start = line_start + indent;
            if start >= end || self.bytes[start] == b'#' {
                self.pos = next;
                continue;
            }
            let line = Line {
                line_start,
                indent,
                start,
                end,
                next,
            };
            self.pending = Some(line);
            return Ok(Some(line));
        }
    }

    fn take_line(&mut self) -> PResult<Line> {
        let line = self
            .peek_line()?
            .ok_or_else(|| syntax("unexpected end of input"))?;
        self.pending = None;
        self.pos = line.next;
        Ok(line)
    }

    fn line_text(&self, line: Line) -> &'a str {
        &self.text[line.start..line.end]
    }

    fn push_tag(&mut self, tag: Option<&'a str>) -> u32 {
        match tag {
            Some(tag) => {
                self.tags.push(tag);
                (self.tags.len() - 1) as u32
            }
            None => NO_TAG,
        }
    }

    fn emit_empty(&mut self, tag: u32) -> PResult<()> {
        self.events
            .push(Event::Scalar(Cow::Borrowed(""), ScalarStyle::Plain, tag));
        Ok(())
    }

    fn enter(&mut self) -> PResult<()> {
        if self.depth >= MAX_DEPTH {
            return Err(syntax("nesting exceeds the supported depth"));
        }
        self.depth += 1;
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn parse_stream(&mut self) -> PResult<Vec<Document<'a>>> {
        let mut docs = Vec::new();
        while let Some(doc) = self.parse_next_document()? {
            docs.push(doc);
        }
        if docs.is_empty() {
            docs.push(Document {
                events: Vec::new(),
                tags: Vec::new(),
            });
        }
        Ok(docs)
    }

    fn parse_next_document(&mut self) -> PResult<Option<Document<'a>>> {
        while let Some(line) = self.peek_line()? {
            if !(line.indent == 0 && self.line_text(line).starts_with('%')) {
                break;
            }
            self.take_line()?;
        }
        let Some(line) = self.peek_line()? else {
            return Ok(None);
        };
        let text = self.line_text(line);
        if line.indent == 0 && is_doc_end(text) {
            self.take_line()?;
            return Ok(Some(Document {
                events: Vec::new(),
                tags: Vec::new(),
            }));
        }

        let mut root_inline: Option<(usize, usize)> = None;
        if line.indent == 0 && is_doc_start(text) {
            let line = self.take_line()?;
            let mut p = line.start + 3;
            while p < line.end && matches!(self.bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p < line.end && self.bytes[p] == b'#' {
                p = line.end;
            }
            if p < line.end {
                root_inline = Some((p, line.end));
            } else {
                if let Some(next) = self.peek_line()? {
                    let next_text = self.line_text(next);
                    if next.indent == 0 && next_text.starts_with('%') {
                        return Ok(Some(Document {
                            events: Vec::new(),
                            tags: Vec::new(),
                        }));
                    }
                    if next.indent == 0 && is_doc_start(next_text) {
                        return Ok(Some(Document {
                            events: Vec::new(),
                            tags: Vec::new(),
                        }));
                    }
                    if next.indent == 0 && is_doc_end(next_text) {
                        self.take_line()?;
                        return Ok(Some(Document {
                            events: Vec::new(),
                            tags: Vec::new(),
                        }));
                    }
                } else {
                    return Ok(Some(Document {
                        events: Vec::new(),
                        tags: Vec::new(),
                    }));
                }
            }
        }

        if let Some((start, end)) = root_inline {
            let inline = &self.text[start..end];
            let starts_flow = starts_flow_collection(inline);
            if is_seq_item(inline)
                || is_explicit_key(inline)
                || (!starts_flow && find_mapping_key(inline).is_some())
            {
                return Err(syntax("mapping values are not allowed in this context"));
            }
            let parsed = self.parse_node_at(start, 0, Ctx::BlockValue, end)?;
            self.finish_block_node(parsed)?;
        } else if let Some(line) = self.peek_line()? {
            let indent = line.indent;
            let text = self.line_text(line);
            if is_seq_item(text) {
                self.parse_block_sequence(indent, None, NO_TAG)?;
            } else if !starts_flow_collection(text)
                && (is_explicit_key(text) || find_mapping_key(text).is_some())
            {
                self.parse_block_mapping(indent, None, NO_TAG)?;
            } else {
                let line = self.take_line()?;
                let parsed = self.parse_node_at(line.start, indent, Ctx::BlockValue, line.end)?;
                self.finish_block_node(parsed)?;
            }
        }

        if let Some(line) = self.peek_line()? {
            let text = self.line_text(line);
            if line.indent == 0 && is_doc_end(text) {
                self.take_line()?;
            } else if !(line.indent == 0 && is_doc_start(text)) {
                return Err(syntax(format!(
                    "unexpected content after document root at line starting at byte {}",
                    line.line_start
                )));
            }
        }

        let doc = Document {
            events: std::mem::take(&mut self.events),
            tags: std::mem::take(&mut self.tags),
        };
        self.anchors.clear();
        self.depth = 0;
        Ok(Some(doc))
    }

    fn parse_block_node_at_next(&mut self, parent_indent: usize) -> PResult<()> {
        let Some(line) = self.peek_line()? else {
            return self.emit_empty(NO_TAG);
        };
        let text = self.line_text(line);
        if is_doc_marker(text) {
            return self.emit_empty(NO_TAG);
        }
        let indent = line.indent;
        if is_seq_item(text) {
            self.parse_block_sequence(indent, None, NO_TAG)
        } else if !starts_flow_collection(text)
            && (is_explicit_key(text) || find_mapping_key(text).is_some())
        {
            self.parse_block_mapping(indent, None, NO_TAG)
        } else {
            let line = self.take_line()?;
            let parsed = self.parse_node_at(
                line.start,
                indent.max(parent_indent),
                Ctx::BlockValue,
                line.end,
            )?;
            self.finish_block_node(parsed)
        }
    }

    fn parse_block_sequence(
        &mut self,
        indent: usize,
        first: Option<Line>,
        tag: u32,
    ) -> PResult<()> {
        self.enter()?;
        self.events.push(Event::SequenceStart(tag));
        let result = self.parse_block_sequence_body(indent, first);
        self.leave();
        result?;
        self.events.push(Event::SequenceEnd);
        Ok(())
    }

    fn parse_block_sequence_body(&mut self, indent: usize, first: Option<Line>) -> PResult<()> {
        let mut first = first;
        loop {
            let line = if let Some(line) = first.take() {
                line
            } else {
                let Some(line) = self.peek_line()? else { break };
                if line.indent < indent {
                    break;
                }
                if line.indent > indent {
                    return Err(syntax("unexpected indentation in sequence"));
                }
                let text = self.line_text(line);
                if is_doc_marker(text) || !is_seq_item(text) {
                    break;
                }
                self.take_line()?
            };
            let text = self.line_text(line);
            if line.indent != indent || !is_seq_item(text) {
                return Err(syntax("invalid sequence entry"));
            }
            let dash = line.start;
            let mut p = dash + 1;
            while p < line.end && self.bytes[p] == b' ' {
                p += 1;
            }
            if p < line.end && self.bytes[p] == b'\t' {
                return Err(syntax("tab after sequence indicator"));
            }
            let content_col = p - line.line_start;
            if p >= line.end || self.bytes[p] == b'#' {
                self.handle_sequence_empty(indent)?;
                continue;
            }
            let rest = &self.text[p..line.end];
            if is_seq_item(rest) {
                let virtual_line = Line {
                    indent: content_col,
                    start: p,
                    ..line
                };
                self.parse_block_sequence(content_col, Some(virtual_line), NO_TAG)?;
            } else if !starts_flow_collection(rest)
                && (is_explicit_key(rest) || find_mapping_key(rest).is_some())
            {
                let virtual_line = Line {
                    indent: content_col,
                    start: p,
                    ..line
                };
                self.parse_block_mapping(content_col, Some(virtual_line), NO_TAG)?;
            } else {
                let parsed = self.parse_node_at(p, indent, Ctx::BlockValue, line.end)?;
                self.finish_block_node(parsed)?;
            }
        }
        Ok(())
    }

    fn handle_sequence_empty(&mut self, indent: usize) -> PResult<()> {
        if let Some(next) = self.peek_line()? {
            let next_text = self.line_text(next);
            if !is_doc_marker(next_text) && next.indent > indent {
                return self.parse_block_node_at_next(indent);
            }
        }
        self.emit_empty(NO_TAG)
    }

    fn handle_mapping_empty_value(&mut self, indent: usize) -> PResult<()> {
        if let Some(next) = self.peek_line()? {
            let next_text = self.line_text(next);
            if is_doc_marker(next_text) {
                return self.emit_empty(NO_TAG);
            }
            if next.indent > indent {
                return self.parse_block_node_at_next(indent);
            }
            if next.indent == indent && is_seq_item(next_text) {
                return self.parse_block_sequence(indent, None, NO_TAG);
            }
        }
        self.emit_empty(NO_TAG)
    }

    fn parse_block_mapping(&mut self, indent: usize, first: Option<Line>, tag: u32) -> PResult<()> {
        self.enter()?;
        self.events.push(Event::MappingStart(tag));
        let result = self.parse_block_mapping_body(indent, first);
        self.leave();
        result?;
        self.events.push(Event::MappingEnd);
        Ok(())
    }

    fn parse_block_mapping_body(&mut self, indent: usize, first: Option<Line>) -> PResult<()> {
        let mut first = first;
        loop {
            let line = if let Some(line) = first.take() {
                line
            } else {
                let Some(line) = self.peek_line()? else { break };
                if line.indent < indent {
                    break;
                }
                if line.indent > indent {
                    return Err(syntax("unexpected indentation in mapping"));
                }
                let text = self.line_text(line);
                if is_doc_marker(text) || is_seq_item(text) {
                    break;
                }
                self.take_line()?
            };
            let text = self.line_text(line);
            if line.indent != indent {
                return Err(syntax("invalid mapping indentation"));
            }
            if is_explicit_key(text) {
                self.parse_explicit_entry(indent, line)?;
                continue;
            }
            let Some((key_end, colon)) = find_mapping_key_offsets(text, line.start) else {
                return Err(syntax(format!(
                    "expected a mapping key at byte {}",
                    line.start
                )));
            };
            let trimmed_end = text[..key_end - line.start]
                .trim_end_matches([' ', '\t'])
                .len();
            if trimmed_end == 0 {
                return Err(syntax("expected a mapping key"));
            }
            self.parse_key_at(line.start, key_end, indent)?;
            let mut p = colon + 1;
            while p < line.end && matches!(self.bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p >= line.end || self.bytes[p] == b'#' {
                self.handle_mapping_empty_value(indent)?;
            } else {
                let parsed = self.parse_node_at(p, indent, Ctx::BlockValue, line.end)?;
                self.finish_block_node(parsed)?;
            }
        }
        Ok(())
    }

    fn parse_explicit_entry(&mut self, indent: usize, line: Line) -> PResult<()> {
        let mut p = line.start + 1;
        while p < line.end && matches!(self.bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if p >= line.end || self.bytes[p] == b'#' {
            self.emit_empty(NO_TAG)?;
        } else {
            let parsed = self.parse_node_at(p, indent, Ctx::BlockKey, line.end)?;
            match parsed {
                ParsedEnd::Inline(end) => {
                    self.validate_line_suffix(end)?;
                }
                ParsedEnd::LineStart(next) => {
                    self.pos = next;
                }
            }
        }
        if let Some(next) = self.peek_line()?
            && next.indent == indent
            && is_explicit_value(self.line_text(next))
        {
            let line = self.take_line()?;
            let mut p = line.start + 1;
            while p < line.end && matches!(self.bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p >= line.end || self.bytes[p] == b'#' {
                self.handle_mapping_empty_value(indent)?;
            } else {
                let rest = &self.text[p..line.end];
                if is_seq_item(rest) {
                    let content_col = p - line.line_start;
                    let virtual_line = Line {
                        indent: content_col,
                        start: p,
                        ..line
                    };
                    self.parse_block_sequence(content_col, Some(virtual_line), NO_TAG)?;
                } else if !starts_flow_collection(rest)
                    && (is_explicit_key(rest) || find_mapping_key(rest).is_some())
                {
                    let content_col = p - line.line_start;
                    let virtual_line = Line {
                        indent: content_col,
                        start: p,
                        ..line
                    };
                    self.parse_block_mapping(content_col, Some(virtual_line), NO_TAG)?;
                } else {
                    let parsed = self.parse_node_at(p, indent, Ctx::BlockValue, line.end)?;
                    self.finish_block_node(parsed)?;
                }
            }
            return Ok(());
        }
        self.emit_empty(NO_TAG)
    }

    fn parse_key_at(&mut self, start: usize, key_end: usize, indent: usize) -> PResult<()> {
        let key_end_trimmed = {
            let mut end = key_end;
            while end > start && matches!(self.bytes[end - 1], b' ' | b'\t') {
                end -= 1;
            }
            end
        };
        if key_end_trimmed == start {
            return self.emit_empty(NO_TAG);
        }
        let parsed = self.parse_node_at(start, indent, Ctx::BlockKey, key_end_trimmed)?;
        match parsed {
            ParsedEnd::Inline(end) if end == key_end_trimmed => Ok(()),
            ParsedEnd::Inline(_) | ParsedEnd::LineStart(_) => Err(syntax("invalid mapping key")),
        }
    }

    fn finish_block_node(&mut self, parsed: ParsedEnd) -> PResult<()> {
        match parsed {
            ParsedEnd::LineStart(next) => {
                self.pos = next;
                Ok(())
            }
            ParsedEnd::Inline(end) => self.validate_line_suffix(end),
        }
    }

    fn validate_line_suffix(&mut self, end: usize) -> PResult<()> {
        let rest = &self.bytes[end..];
        let line_end = match memchr::memchr2(b'\n', b'\r', rest) {
            Some(rel) => end + rel,
            None => self.bytes.len(),
        };
        let suffix = &self.text[end..line_end];
        let trimmed = suffix.trim_matches(|c| c == ' ' || c == '\t');
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            return Err(syntax(format!(
                "unexpected trailing content `{trimmed}` at byte {end}"
            )));
        }
        self.pos = if line_end < self.bytes.len() {
            if self.bytes[line_end] == b'\r' && self.bytes.get(line_end + 1) == Some(&b'\n') {
                line_end + 2
            } else {
                line_end + 1
            }
        } else {
            line_end
        };
        Ok(())
    }

    fn parse_property_continuation(&mut self, indent: usize) -> PResult<()> {
        let next = self.take_line()?;
        let parsed = self.parse_node_at(next.start, indent, Ctx::BlockValue, next.end)?;
        self.finish_block_node(parsed)
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_node_at(
        &mut self,
        start: usize,
        parent_indent: usize,
        ctx: Ctx,
        boundary: usize,
    ) -> PResult<ParsedEnd> {
        let mut p = start;
        let mut anchor: Option<&'a str> = None;
        let mut tag: Option<&'a str> = None;
        loop {
            while p < boundary && matches!(self.bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p >= boundary {
                break;
            }
            match self.bytes[p] {
                b'&' => {
                    let name_start = p + 1;
                    let mut q = name_start;
                    while q < boundary && !is_prop_end(self.bytes[q]) {
                        q += 1;
                    }
                    if q == name_start {
                        return Err(syntax("empty anchor name"));
                    }
                    anchor = Some(&self.text[name_start..q]);
                    p = q;
                }
                b'!' => {
                    let tag_start = p;
                    if self.bytes.get(p + 1) == Some(&b'<') {
                        let Some(rel) = memchr::memchr(b'>', &self.bytes[p + 2..boundary]) else {
                            return Err(syntax("unterminated verbatim tag"));
                        };
                        p = p + 2 + rel + 1;
                    } else {
                        p += 1;
                        while p < boundary && !is_prop_end(self.bytes[p]) {
                            p += 1;
                        }
                    }
                    tag = Some(&self.text[tag_start..p]);
                }
                _ => break,
            }
        }
        let tag_idx = self.push_tag(tag);
        while p < boundary && matches!(self.bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if p >= boundary || self.bytes[p] == b'#' {
            if ctx == Ctx::BlockKey {
                if let Some(anchor) = anchor {
                    self.anchors.insert(anchor, self.events.len());
                }
                self.emit_empty(tag_idx)?;
                return Ok(ParsedEnd::Inline(boundary));
            }
            if (tag.is_some() || anchor.is_some())
                && let Some(next) = self.peek_line()?
            {
                let next_text = self.line_text(next);
                if !is_doc_marker(next_text) && next.indent > parent_indent {
                    if let Some(anchor) = anchor {
                        self.anchors.insert(anchor, self.events.len());
                    }
                    let next_indent = next.indent;
                    if is_seq_item(next_text) {
                        self.parse_block_sequence(next_indent, None, tag_idx)?;
                    } else if !starts_flow_collection(next_text)
                        && (is_explicit_key(next_text) || find_mapping_key(next_text).is_some())
                    {
                        self.parse_block_mapping(next_indent, None, tag_idx)?;
                    } else {
                        self.enter()?;
                        let result = self.parse_property_continuation(next_indent);
                        self.leave();
                        result?;
                    }
                    return Ok(ParsedEnd::LineStart(self.pos));
                }
            }
            if let Some(anchor) = anchor {
                self.anchors.insert(anchor, self.events.len());
            }
            self.emit_empty(tag_idx)?;
            return Ok(ParsedEnd::Inline(p.min(boundary)));
        }

        if self.bytes[p] == b'*' {
            if anchor.is_some() || tag.is_some() {
                return Err(syntax("alias cannot have node properties"));
            }
            let name_start = p + 1;
            let mut q = name_start;
            while q < boundary && !is_prop_end(self.bytes[q]) {
                q += 1;
            }
            let name = &self.text[name_start..q];
            let target = *self
                .anchors
                .get(name)
                .ok_or_else(|| syntax(format!("unknown anchor `{name}`")))?;
            self.events.push(Event::Alias(target));
            return Ok(ParsedEnd::Inline(q));
        }

        if let Some(anchor) = anchor {
            self.anchors.insert(anchor, self.events.len());
        }

        match self.bytes[p] {
            b'{' => {
                let end = self.parse_flow_mapping(p, tag_idx)?;
                if ctx == Ctx::BlockKey && end > boundary {
                    return Err(syntax("mapping key spans lines"));
                }
                Ok(ParsedEnd::Inline(end))
            }
            b'[' => {
                let end = self.parse_flow_sequence(p, tag_idx)?;
                if ctx == Ctx::BlockKey && end > boundary {
                    return Err(syntax("mapping key spans lines"));
                }
                Ok(ParsedEnd::Inline(end))
            }
            b'\'' => {
                let (value, end) = self.parse_single_quoted(p)?;
                if ctx == Ctx::BlockKey && end > boundary {
                    return Err(syntax("quoted key spans lines"));
                }
                self.events
                    .push(Event::Scalar(value, ScalarStyle::SingleQuoted, tag_idx));
                Ok(ParsedEnd::Inline(end))
            }
            b'"' => {
                let (value, end) = self.parse_double_quoted(p)?;
                if ctx == Ctx::BlockKey && end > boundary {
                    return Err(syntax("quoted key spans lines"));
                }
                self.events
                    .push(Event::Scalar(value, ScalarStyle::DoubleQuoted, tag_idx));
                Ok(ParsedEnd::Inline(end))
            }
            b'|' | b'>' => {
                if ctx == Ctx::BlockKey {
                    return Err(syntax("block scalar cannot be a mapping key"));
                }
                let (value, style, next) = self.parse_block_scalar(p, boundary, parent_indent)?;
                self.events
                    .push(Event::Scalar(Cow::Owned(value), style, tag_idx));
                Ok(ParsedEnd::LineStart(next))
            }
            _ => {
                if let Some((value, end, consumed_lines)) =
                    self.parse_block_plain(p, boundary, parent_indent, ctx)?
                {
                    self.events
                        .push(Event::Scalar(value, ScalarStyle::Plain, tag_idx));
                    if consumed_lines {
                        Ok(ParsedEnd::LineStart(self.pos))
                    } else {
                        Ok(ParsedEnd::Inline(end))
                    }
                } else {
                    Err(syntax("expected a node"))
                }
            }
        }
    }

    fn parse_block_plain(
        &mut self,
        start: usize,
        boundary: usize,
        parent_indent: usize,
        ctx: Ctx,
    ) -> PResult<Option<(Cow<'a, str>, usize, bool)>> {
        let bytes = self.bytes;
        let text = self.text;
        check_plain_start(&bytes[start..boundary])?;
        let mut i = start;
        let mut comment = false;
        while i < boundary {
            let b = bytes[i];
            if b == b'#' && (i == start || matches!(bytes[i - 1], b' ' | b'\t')) {
                comment = true;
                break;
            }
            if ctx == Ctx::BlockValue && b == b':' {
                let next = bytes.get(i + 1).copied();
                if i + 1 >= boundary || matches!(next, Some(b' ' | b'\t')) {
                    return Err(syntax("mapping values are not allowed in this context"));
                }
            }
            if b == b'\t' && i == start {
                return Err(syntax("tab cannot start a plain scalar"));
            }
            i += 1;
        }
        let mut value_end = i;
        while value_end > start && matches!(bytes[value_end - 1], b' ' | b'\t') {
            value_end -= 1;
        }
        if value_end == start {
            return Ok(Some((Cow::Borrowed(""), start, false)));
        }
        if ctx == Ctx::BlockKey || comment {
            return Ok(Some((
                Cow::Borrowed(&text[start..value_end]),
                if comment { i } else { value_end },
                false,
            )));
        }
        let bytes = self.bytes;
        let mut scan = self.pos;
        let mut pending_breaks = 0usize;
        let mut owned: Option<String> = None;
        let mut committed = self.pos;
        loop {
            if scan >= bytes.len() {
                break;
            }
            let (end, next, _) = line_bounds(bytes, scan);
            let line = &text[scan..end];
            let indent = line.bytes().take_while(|&b| b == b' ').count();
            let content = &line[indent..];
            if content.is_empty() {
                pending_breaks += 1;
                scan = next;
                continue;
            }
            if content.starts_with('#') {
                break;
            }
            if indent <= parent_indent {
                break;
            }
            if is_doc_marker(content)
                || is_seq_item(content)
                || is_explicit_key(content)
                || find_mapping_key(content).is_some()
            {
                break;
            }
            let mut content_end = content.len();
            let content_bytes = content.as_bytes();
            let mut k = 0;
            while k < content_bytes.len() {
                if content_bytes[k] == b'#'
                    && (k == 0 || matches!(content_bytes[k - 1], b' ' | b'\t'))
                {
                    content_end = k;
                    break;
                }
                k += 1;
            }
            let trimmed = content[..content_end].trim_matches(|c| c == ' ' || c == '\t');
            if trimmed.is_empty() {
                pending_breaks += 1;
                scan = next;
                continue;
            }
            let out = owned.get_or_insert_with(|| text[start..value_end].to_string());
            if pending_breaks > 0 {
                for _ in 0..pending_breaks {
                    out.push('\n');
                }
            } else {
                out.push(' ');
            }
            pending_breaks = 0;
            out.push_str(trimmed);
            scan = next;
            committed = next;
        }
        if let Some(owned) = owned {
            self.pos = committed;
            Ok(Some((Cow::Owned(owned), self.pos, true)))
        } else {
            Ok(Some((
                Cow::Borrowed(&text[start..value_end]),
                if comment { i } else { value_end },
                false,
            )))
        }
    }

    fn parse_single_quoted(&mut self, start: usize) -> PResult<(Cow<'a, str>, usize)> {
        let text = self.text;
        let bytes = self.bytes;
        let mut i = start + 1;
        let mut owned: Option<String> = None;
        let mut segment_start = i;
        loop {
            if i >= bytes.len() {
                return Err(syntax("unterminated single-quoted scalar"));
            }
            let b = bytes[i];
            match b {
                b'\'' => {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        let out = owned.get_or_insert_with(String::new);
                        if segment_start < i {
                            out.push_str(&text[segment_start..i]);
                        }
                        out.push('\'');
                        i += 2;
                        segment_start = i;
                        continue;
                    }
                    let end = i + 1;
                    let value = match owned {
                        Some(mut out) => {
                            if segment_start < i {
                                out.push_str(&text[segment_start..i]);
                            }
                            Cow::Owned(out)
                        }
                        None => Cow::Borrowed(&text[start + 1..i]),
                    };
                    return Ok((value, end));
                }
                b'\n' | b'\r' => {
                    let out = owned.get_or_insert_with(String::new);
                    if segment_start < i {
                        out.push_str(&text[segment_start..i]);
                    }
                    while out.ends_with([' ', '\t']) {
                        out.pop();
                    }
                    let (end, next, _) = line_bounds(bytes, i);
                    let _ = end;
                    let mut breaks = 1usize;
                    i = next;
                    loop {
                        // strip indentation and detect blank lines
                        let line_start = i;
                        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                            i += 1;
                        }
                        if i < bytes.len() && matches!(bytes[i], b'\n' | b'\r') {
                            let (_, next, _) = line_bounds(bytes, i);
                            i = next;
                            breaks += 1;
                            let _ = line_start;
                            continue;
                        }
                        break;
                    }
                    if breaks == 1 {
                        out.push(' ');
                    } else {
                        for _ in 1..breaks {
                            out.push('\n');
                        }
                    }
                    segment_start = i;
                }
                _ => i += 1,
            }
        }
    }

    fn parse_double_quoted(&mut self, start: usize) -> PResult<(Cow<'a, str>, usize)> {
        let text = self.text;
        let bytes = self.bytes;
        let mut i = start + 1;
        let mut owned: Option<String> = None;
        let mut segment_start = i;
        loop {
            if i >= bytes.len() {
                return Err(syntax("unterminated double-quoted scalar"));
            }
            let b = bytes[i];
            match b {
                b'"' => {
                    let end = i + 1;
                    let value = match owned {
                        Some(mut out) => {
                            if segment_start < i {
                                out.push_str(&text[segment_start..i]);
                            }
                            Cow::Owned(out)
                        }
                        None => Cow::Borrowed(&text[start + 1..i]),
                    };
                    return Ok((value, end));
                }
                b'\\' => {
                    let out = owned.get_or_insert_with(String::new);
                    if segment_start < i {
                        out.push_str(&text[segment_start..i]);
                    }
                    i += 1;
                    if i >= bytes.len() {
                        return Err(syntax("unterminated escape in double-quoted scalar"));
                    }
                    match bytes[i] {
                        b'0' => {
                            out.push('\0');
                            i += 1;
                        }
                        b'a' => {
                            out.push('\u{7}');
                            i += 1;
                        }
                        b'b' => {
                            out.push('\u{8}');
                            i += 1;
                        }
                        b't' | b'\t' => {
                            out.push('\t');
                            i += 1;
                        }
                        b'n' => {
                            out.push('\n');
                            i += 1;
                        }
                        b'v' => {
                            out.push('\u{b}');
                            i += 1;
                        }
                        b'f' => {
                            out.push('\u{c}');
                            i += 1;
                        }
                        b'r' => {
                            out.push('\r');
                            i += 1;
                        }
                        b'e' => {
                            out.push('\u{1b}');
                            i += 1;
                        }
                        b' ' => {
                            out.push(' ');
                            i += 1;
                        }
                        b'"' => {
                            out.push('"');
                            i += 1;
                        }
                        b'/' => {
                            out.push('/');
                            i += 1;
                        }
                        b'\\' => {
                            out.push('\\');
                            i += 1;
                        }
                        b'N' => {
                            out.push('\u{85}');
                            i += 1;
                        }
                        b'_' => {
                            out.push('\u{a0}');
                            i += 1;
                        }
                        b'L' => {
                            out.push('\u{2028}');
                            i += 1;
                        }
                        b'P' => {
                            out.push('\u{2029}');
                            i += 1;
                        }
                        b'x' | b'u' | b'U' => {
                            let digits = match bytes[i] {
                                b'x' => 2,
                                b'u' => 4,
                                _ => 8,
                            };
                            i += 1;
                            let hex_end = i + digits;
                            let Some(hex_bytes) = bytes.get(i..hex_end) else {
                                return Err(syntax("short hex escape"));
                            };
                            if !hex_bytes.iter().all(u8::is_ascii_hexdigit) {
                                return Err(syntax("invalid hex escape"));
                            }
                            let hex = std::str::from_utf8(hex_bytes)
                                .map_err(|_| syntax("invalid hex escape"))?;
                            let value = u32::from_str_radix(hex, 16)
                                .map_err(|_| syntax("invalid hex escape"))?;
                            let ch = char::from_u32(value)
                                .ok_or_else(|| syntax("invalid unicode escape"))?;
                            out.push(ch);
                            i = hex_end;
                        }
                        b'\n' | b'\r' => {
                            let (_, next, _) = line_bounds(bytes, i);
                            i = next;
                            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                                i += 1;
                            }
                        }
                        _ => return Err(syntax("unsupported escape in double-quoted scalar")),
                    }
                    segment_start = i;
                }
                b'\n' | b'\r' => {
                    let out = owned.get_or_insert_with(String::new);
                    if segment_start < i {
                        out.push_str(&text[segment_start..i]);
                    }
                    while out.ends_with([' ', '\t']) {
                        out.pop();
                    }
                    let (_, next, _) = line_bounds(bytes, i);
                    let mut breaks = 1usize;
                    i = next;
                    loop {
                        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                            i += 1;
                        }
                        if i < bytes.len() && matches!(bytes[i], b'\n' | b'\r') {
                            let (_, next, _) = line_bounds(bytes, i);
                            i = next;
                            breaks += 1;
                            continue;
                        }
                        break;
                    }
                    if breaks == 1 {
                        out.push(' ');
                    } else {
                        for _ in 1..breaks {
                            out.push('\n');
                        }
                    }
                    segment_start = i;
                }
                _ => i += 1,
            }
        }
    }

    fn parse_block_scalar(
        &mut self,
        start: usize,
        boundary: usize,
        parent_indent: usize,
    ) -> PResult<(String, ScalarStyle, usize)> {
        let bytes = self.bytes;
        let text = self.text;
        let literal = bytes[start] == b'|';
        let mut chomp = 0i8; // 0 clip, -1 strip, 1 keep
        let mut explicit_indent: Option<usize> = None;
        let mut i = start + 1;
        while i < boundary {
            match bytes[i] {
                b' ' | b'\t' => break,
                b'+' => {
                    if chomp != 0 {
                        return Err(syntax("duplicate chomping indicator"));
                    }
                    chomp = 1;
                    i += 1;
                }
                b'-' => {
                    if chomp != 0 {
                        return Err(syntax("duplicate chomping indicator"));
                    }
                    chomp = -1;
                    i += 1;
                }
                b'0'..=b'9' => {
                    if explicit_indent.is_some() {
                        return Err(syntax("duplicate indentation indicator"));
                    }
                    explicit_indent = Some((bytes[i] - b'0') as usize);
                    i += 1;
                }
                b'#' if i > start + 1 && matches!(bytes[i - 1], b' ' | b'\t') => break,
                _ => return Err(syntax("invalid block scalar header")),
            }
        }
        // ensure only whitespace/comment remains on the header line
        let mut j = i;
        while j < boundary && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        if j < boundary && bytes[j] != b'#' {
            return Err(syntax("invalid block scalar header"));
        }

        let mut pos = self.pos;
        let mut lines: Vec<(&'a str, bool)> = Vec::new();
        let mut leading_blank: Vec<(&'a str, bool)> = Vec::new();
        let mut content_indent: Option<usize> = explicit_indent.map(|d| parent_indent + d);
        let mut saw_content = false;
        loop {
            if pos >= bytes.len() {
                break;
            }
            let line_start = pos;
            let (end, next, terminated) = line_bounds(bytes, line_start);
            let line = &text[line_start..end];
            let indent = line.bytes().take_while(|&b| b == b' ').count();
            let is_blank = line.bytes().all(|b| b == b' ');
            if is_blank {
                if let Some(expected) = content_indent {
                    if line.len() > expected {
                        lines.push((&line[expected..], terminated));
                        saw_content = true;
                    } else {
                        lines.push(("", terminated));
                    }
                    pos = next;
                    continue;
                }
                leading_blank.push(("", terminated));
                pos = next;
                continue;
            }
            if indent <= parent_indent {
                break;
            }
            let expected = *content_indent.get_or_insert(indent);
            if !saw_content && !leading_blank.is_empty() {
                lines.append(&mut leading_blank);
            } else {
                leading_blank.clear();
            }
            if indent < expected {
                lines.push(("", false));
                saw_content = true;
                pos = next;
                continue;
            }
            let content = &line[expected..];
            if content.is_empty() {
                lines.push(("", terminated));
            } else {
                lines.push((content, terminated));
            }
            saw_content = true;
            pos = next;
        }
        self.pos = pos;
        self.pending = None;

        // Trim trailing blank lines for clip/strip, preserving them for keep.
        let mut end_lines = lines.len();
        while end_lines > 0 && lines[end_lines - 1].0.is_empty() {
            end_lines -= 1;
        }
        let trailing_blank_breaks = lines[end_lines..]
            .iter()
            .filter(|(_, terminated)| *terminated)
            .count();
        let last_terminated = lines
            .get(end_lines.wrapping_sub(1))
            .is_some_and(|(_, terminated)| *terminated);

        let mut result = String::new();
        let mut pending_breaks = 0usize;
        let mut wrote_content = false;
        let mut previous_more_indented = false;
        for (content, terminated) in &lines[..end_lines] {
            if content.is_empty() {
                if *terminated {
                    pending_breaks += 1;
                }
                continue;
            }
            if wrote_content {
                if literal {
                    for _ in 0..=pending_breaks {
                        result.push('\n');
                    }
                } else if pending_breaks > 0 {
                    let more_indented = content.starts_with([' ', '\t']);
                    let breaks =
                        pending_breaks + usize::from(previous_more_indented || more_indented);
                    for _ in 0..breaks {
                        result.push('\n');
                    }
                } else {
                    let more_indented = content.starts_with([' ', '\t']);
                    if previous_more_indented || more_indented {
                        result.push('\n');
                    } else {
                        result.push(' ');
                    }
                }
            } else if pending_breaks > 0 {
                for _ in 0..pending_breaks {
                    result.push('\n');
                }
            }
            pending_breaks = 0;
            previous_more_indented = content.starts_with([' ', '\t']);
            result.push_str(content);
            wrote_content = true;
            let _ = last_terminated;
        }
        match chomp {
            -1 => {}
            0 => {
                if wrote_content && last_terminated {
                    result.push('\n');
                }
            }
            1 => {
                if wrote_content && last_terminated {
                    result.push('\n');
                }
                for _ in 0..(pending_breaks + trailing_blank_breaks) {
                    result.push('\n');
                }
            }
            _ => unreachable!(),
        }
        Ok((
            result,
            if literal {
                ScalarStyle::Literal
            } else {
                ScalarStyle::Folded
            },
            pos,
        ))
    }

    fn parse_flow_mapping(&mut self, start: usize, tag: u32) -> PResult<usize> {
        self.enter()?;
        let result = self.parse_flow_mapping_body(start, tag);
        self.leave();
        result
    }

    fn parse_flow_mapping_body(&mut self, start: usize, tag: u32) -> PResult<usize> {
        let bytes = self.bytes;
        let mut pos = start + 1;
        self.events.push(Event::MappingStart(tag));
        loop {
            self.skip_flow_ws(&mut pos);
            if pos >= bytes.len() {
                return Err(syntax("unterminated flow mapping"));
            }
            if bytes[pos] == b'}' {
                pos += 1;
                break;
            }
            if bytes[pos] == b'?' && is_flow_sep(bytes.get(pos + 1).copied()) {
                pos += 1;
                self.skip_flow_ws(&mut pos);
            }
            if pos < bytes.len() && bytes[pos] == b':' {
                return Err(syntax("expected a flow mapping key"));
            } else {
                self.parse_flow_node(&mut pos, FlowRole::Key)?;
            }
            self.skip_flow_ws(&mut pos);
            if pos < bytes.len() && bytes[pos] == b':' {
                pos += 1;
                self.skip_flow_ws(&mut pos);
                if pos >= bytes.len() || bytes[pos] == b',' || bytes[pos] == b'}' {
                    self.emit_empty(NO_TAG)?;
                } else {
                    self.parse_flow_node(&mut pos, FlowRole::Value)?;
                }
            } else {
                self.emit_empty(NO_TAG)?;
            }
            self.skip_flow_ws(&mut pos);
            if pos >= bytes.len() {
                return Err(syntax("unterminated flow mapping"));
            }
            match bytes[pos] {
                b',' => {
                    pos += 1;
                }
                b'}' => {
                    pos += 1;
                    break;
                }
                _ => return Err(syntax("expected ',' or '}' in flow mapping")),
            }
        }
        self.events.push(Event::MappingEnd);
        Ok(pos)
    }

    fn parse_flow_sequence(&mut self, start: usize, tag: u32) -> PResult<usize> {
        self.enter()?;
        let result = self.parse_flow_sequence_body(start, tag);
        self.leave();
        result
    }

    fn parse_flow_sequence_body(&mut self, start: usize, tag: u32) -> PResult<usize> {
        let bytes = self.bytes;
        let mut pos = start + 1;
        self.events.push(Event::SequenceStart(tag));
        loop {
            self.skip_flow_ws(&mut pos);
            if pos >= bytes.len() {
                return Err(syntax("unterminated flow sequence"));
            }
            if bytes[pos] == b']' {
                pos += 1;
                break;
            }
            if bytes[pos] == b',' {
                return Err(syntax("expected a flow sequence entry"));
            }
            self.parse_flow_node(&mut pos, FlowRole::Value)?;
            self.skip_flow_ws(&mut pos);
            if pos >= bytes.len() {
                return Err(syntax("unterminated flow sequence"));
            }
            match bytes[pos] {
                b',' => pos += 1,
                b']' => {
                    pos += 1;
                    break;
                }
                _ => return Err(syntax("expected ',' or ']' in flow sequence")),
            }
        }
        self.events.push(Event::SequenceEnd);
        Ok(pos)
    }

    fn skip_flow_ws(&self, pos: &mut usize) {
        let bytes = self.bytes;
        loop {
            while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t' | b'\n' | b'\r') {
                *pos += 1;
            }
            if *pos < bytes.len() && bytes[*pos] == b'#' {
                while *pos < bytes.len() && !matches!(bytes[*pos], b'\n' | b'\r') {
                    *pos += 1;
                }
                continue;
            }
            break;
        }
    }

    fn parse_flow_node(&mut self, pos: &mut usize, role: FlowRole) -> PResult<()> {
        let bytes = self.bytes;
        let text = self.text;
        self.skip_flow_ws(pos);
        let mut p = *pos;
        let mut anchor: Option<&'a str> = None;
        let mut tag: Option<&'a str> = None;
        loop {
            if p >= bytes.len() {
                break;
            }
            match bytes[p] {
                b'&' => {
                    let name_start = p + 1;
                    let mut q = name_start;
                    while q < bytes.len() && !is_flow_prop_end(bytes[q]) {
                        q += 1;
                    }
                    if q == name_start {
                        return Err(syntax("empty anchor name"));
                    }
                    anchor = Some(&text[name_start..q]);
                    p = q;
                }
                b'!' => {
                    let tag_start = p;
                    if bytes.get(p + 1) == Some(&b'<') {
                        let Some(rel) = memchr::memchr(b'>', &bytes[p + 2..]) else {
                            return Err(syntax("unterminated verbatim tag"));
                        };
                        p = p + 2 + rel + 1;
                    } else {
                        p += 1;
                        while p < bytes.len() && !is_flow_prop_end(bytes[p]) {
                            p += 1;
                        }
                    }
                    tag = Some(&text[tag_start..p]);
                }
                _ => break,
            }
            self.skip_flow_ws(&mut p);
        }
        let tag_idx = self.push_tag(tag);
        if p >= bytes.len() || matches!(bytes[p], b',' | b']' | b'}') {
            if let Some(anchor) = anchor {
                self.anchors.insert(anchor, self.events.len());
            }
            self.emit_empty(tag_idx)?;
            *pos = p;
            return Ok(());
        }
        if bytes[p] == b'*' {
            if anchor.is_some() || tag.is_some() {
                return Err(syntax("alias cannot have node properties"));
            }
            let name_start = p + 1;
            let mut q = name_start;
            while q < bytes.len() && !is_flow_prop_end(bytes[q]) {
                q += 1;
            }
            let name = &text[name_start..q];
            let target = *self
                .anchors
                .get(name)
                .ok_or_else(|| syntax(format!("unknown anchor `{name}`")))?;
            self.events.push(Event::Alias(target));
            *pos = q;
            return Ok(());
        }
        if let Some(anchor) = anchor {
            self.anchors.insert(anchor, self.events.len());
        }
        match bytes[p] {
            b'{' => {
                let end = self.parse_flow_mapping(p, tag_idx)?;
                *pos = end;
            }
            b'[' => {
                let end = self.parse_flow_sequence(p, tag_idx)?;
                *pos = end;
            }
            b'\'' => {
                let (value, end) = self.parse_single_quoted(p)?;
                self.events
                    .push(Event::Scalar(value, ScalarStyle::SingleQuoted, tag_idx));
                *pos = end;
            }
            b'"' => {
                let (value, end) = self.parse_double_quoted(p)?;
                self.events
                    .push(Event::Scalar(value, ScalarStyle::DoubleQuoted, tag_idx));
                *pos = end;
            }
            b'|' | b'>' => return Err(syntax("block scalar is not allowed in flow context")),
            _ => {
                let (value, end) = self.parse_flow_plain(p, role)?;
                self.events
                    .push(Event::Scalar(value, ScalarStyle::Plain, tag_idx));
                *pos = end;
            }
        }
        Ok(())
    }

    fn parse_flow_plain(&mut self, start: usize, role: FlowRole) -> PResult<(Cow<'a, str>, usize)> {
        let bytes = self.bytes;
        let text = self.text;
        check_plain_start(&bytes[start..])?;
        let mut i = start;
        let mut segment = start;
        let mut owned: Option<String> = None;
        loop {
            if i >= bytes.len() {
                break;
            }
            let b = bytes[i];
            match b {
                b',' | b']' | b'}' | b'[' | b'{' => break,
                b':' => {
                    if role == FlowRole::Key {
                        break;
                    }
                    let next = bytes.get(i + 1).copied();
                    if next.is_none()
                        || is_flow_sep(next)
                        || matches!(next, Some(b' ' | b'\t' | b'\n' | b'\r'))
                    {
                        break;
                    }
                }
                b'#' if i == start || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r') => {
                    break;
                }
                b'\n' | b'\r' => {
                    if role == FlowRole::Key {
                        break;
                    }
                    let mut trimmed_end = i;
                    while trimmed_end > segment && matches!(bytes[trimmed_end - 1], b' ' | b'\t') {
                        trimmed_end -= 1;
                    }
                    let mut breaks = 0usize;
                    let mut scan = i;
                    loop {
                        let (_, next, _) = line_bounds(bytes, scan);
                        breaks += 1;
                        scan = next;
                        while scan < bytes.len() && matches!(bytes[scan], b' ' | b'\t') {
                            scan += 1;
                        }
                        if scan < bytes.len() && matches!(bytes[scan], b'\n' | b'\r') {
                            continue;
                        }
                        break;
                    }
                    let next_char = bytes.get(scan).copied();
                    let stops = match next_char {
                        None => true,
                        Some(b',' | b']' | b'}' | b'[' | b'{') => true,
                        Some(b':') if role == FlowRole::Key => true,
                        _ => false,
                    };
                    if stops {
                        break;
                    }
                    let out = owned.get_or_insert_with(String::new);
                    out.push_str(&text[segment..trimmed_end]);
                    if breaks == 1 {
                        out.push(' ');
                    } else {
                        for _ in 1..breaks {
                            out.push('\n');
                        }
                    }
                    i = scan;
                    segment = scan;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        let mut trimmed_end = i;
        while trimmed_end > segment && matches!(bytes[trimmed_end - 1], b' ' | b'\t') {
            trimmed_end -= 1;
        }
        if owned.is_none() && trimmed_end == start {
            return Err(syntax("empty flow scalar"));
        }
        let value = match owned {
            Some(mut out) => {
                out.push_str(&text[segment..trimmed_end]);
                Cow::Owned(out)
            }
            None => Cow::Borrowed(&text[start..trimmed_end]),
        };
        Ok((value, i))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlowRole {
    Key,
    Value,
}

fn is_flow_sep(next: Option<u8>) -> bool {
    matches!(next, None | Some(b',' | b']' | b'}' | b'[' | b'{'))
}

fn is_prop_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b',' | b'[' | b']' | b'{' | b'}' | b'#')
}

fn starts_flow_collection(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut p = 0usize;
    loop {
        while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        match bytes.get(p) {
            Some(b'{' | b'[') => return true,
            Some(b'&') => {
                p += 1;
                while p < bytes.len() && !is_prop_end(bytes[p]) {
                    p += 1;
                }
            }
            Some(b'!') => {
                p += 1;
                if bytes.get(p) == Some(&b'<') {
                    let Some(rel) = memchr::memchr(b'>', &bytes[p + 1..]) else {
                        return false;
                    };
                    p += rel + 2;
                } else {
                    while p < bytes.len() && !is_prop_end(bytes[p]) {
                        p += 1;
                    }
                }
            }
            _ => return false,
        }
    }
}

fn is_flow_prop_end(b: u8) -> bool {
    is_prop_end(b)
}

#[derive(Clone, Copy)]
enum ParsedEnd {
    Inline(usize),
    LineStart(usize),
}

fn check_plain_start(bytes: &[u8]) -> PResult<()> {
    let Some(&first) = bytes.first() else {
        return Ok(());
    };
    match first {
        b'!' | b'&' | b'*' | b'|' | b'>' | b'%' | b'@' | b'`' | b'\'' | b'"' | b'{' | b'}'
        | b'[' | b']' | b',' | b'#' => Err(syntax("invalid plain scalar start")),
        b'-' | b'?' | b':' if bytes.len() == 1 || matches!(bytes.get(1), Some(b' ' | b'\t')) => {
            Err(syntax("invalid plain scalar start"))
        }
        _ => Ok(()),
    }
}

fn find_mapping_key(text: &str) -> Option<usize> {
    find_mapping_key_offsets(text, 0).map(|(_, colon)| colon)
}

fn find_mapping_key_offsets(text: &str, base: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let colon = match bytes[0] {
        b'\'' => {
            let mut i = 1usize;
            let mut end;
            loop {
                let q = i + memchr::memchr(b'\'', &bytes[i..])?;
                if bytes.get(q + 1) == Some(&b'\'') {
                    i = q + 2;
                    continue;
                }
                end = q + 1;
                break;
            }
            while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
                end += 1;
            }
            end
        }
        b'"' => {
            let mut i = 1usize;
            let mut end;
            loop {
                let q = i + memchr::memchr(b'"', &bytes[i..])?;
                let mut slashes = 0usize;
                let mut k = q;
                while k > 0 && bytes[k - 1] == b'\\' {
                    slashes += 1;
                    k -= 1;
                }
                if slashes % 2 == 1 {
                    i = q + 1;
                    continue;
                }
                end = q + 1;
                break;
            }
            while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
                end += 1;
            }
            end
        }
        _ => {
            let mut i = 0usize;
            loop {
                let rel = memchr::memchr(b':', &bytes[i..])?;
                let at = i + rel;
                let next = bytes.get(at + 1).copied();
                if next.is_none() || matches!(next, Some(b' ' | b'\t')) {
                    break at;
                }
                i = at + 1;
            }
        }
    };
    if bytes.get(colon) != Some(&b':') {
        return None;
    }
    Some((base + colon, base + colon))
}
