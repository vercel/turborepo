use std::borrow::Cow;

use super::{Event, ScalarStyle, Unsupported};

type FResult<T> = Result<T, Unsupported>;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Mapping,
    Sequence,
}

enum State {
    Start,
    Body,
    Closing,
    Done,
}

pub(super) struct LineScanner<'a> {
    text: &'a str,
    pos: usize,
    queue: std::collections::VecDeque<Event<'a>>,
    stack: Vec<(usize, Kind)>,
    pending_child: Option<usize>,
    pending_explicit_value: Option<usize>,
    state: State,
}

impl<'a> LineScanner<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            queue: std::collections::VecDeque::with_capacity(16),
            stack: Vec::new(),
            pending_child: None,
            pending_explicit_value: None,
            state: State::Start,
        }
    }

    pub(super) fn next_event(&mut self) -> FResult<Event<'a>> {
        loop {
            if let Some(ev) = self.queue.pop_front() {
                return Ok(ev);
            }
            match self.state {
                State::Done => return Err(Unsupported::here()),
                State::Closing => {
                    self.state = State::Done;
                    return Ok(Event::StreamEnd);
                }
                State::Start | State::Body => self.advance()?,
            }
        }
    }

    fn advance(&mut self) -> FResult<()> {
        let Some((indent, content)) = self.next_content_line()? else {
            if matches!(self.state, State::Start) {
                return Err(Unsupported::here());
            }
            if self.pending_explicit_value.is_some() {
                return Err(Unsupported::here());
            }
            if self.pending_child.take().is_some() {
                self.queue.push_back(null_scalar());
            }
            while let Some((_, kind)) = self.stack.pop() {
                self.queue.push_back(end_event(kind));
            }
            self.queue.push_back(Event::DocumentEnd);
            self.state = State::Closing;
            return Ok(());
        };

        if matches!(self.state, State::Start) {
            if indent != 0 || is_document_marker(content) {
                return Err(Unsupported::here());
            }
            self.queue.push_back(Event::StreamStart);
            self.queue.push_back(Event::DocumentStart);
            self.queue.push_back(Event::MappingStart(0, None));
            self.stack.push((0, Kind::Mapping));
            self.state = State::Body;
        } else if is_document_marker(content) {
            return Err(Unsupported::here());
        }

        if let Some(key_indent) = self.pending_explicit_value.take() {
            if indent != key_indent {
                return Err(Unsupported::here());
            }
            return self.explicit_value_line(key_indent, content);
        }

        if let Some(key_indent) = self.pending_child.take() {
            if indent > key_indent {
                let kind = if is_sequence_item(content) {
                    Kind::Sequence
                } else {
                    Kind::Mapping
                };
                self.queue.push_back(start_event(kind));
                self.stack.push((indent, kind));
            } else if indent == key_indent && is_sequence_item(content) {
                self.queue.push_back(start_event(Kind::Sequence));
                self.stack.push((indent, Kind::Sequence));
            } else {
                self.queue.push_back(null_scalar());
            }
        }

        while let Some(&(open_indent, kind)) = self.stack.last() {
            if indent < open_indent
                || (indent == open_indent && kind == Kind::Sequence && !is_sequence_item(content))
            {
                self.queue.push_back(end_event(kind));
                self.stack.pop();
            } else {
                break;
            }
        }

        let Some(&(open_indent, kind)) = self.stack.last() else {
            return Err(Unsupported::here());
        };
        if indent != open_indent {
            return Err(Unsupported::here());
        }

        match kind {
            Kind::Mapping => self.key_line(indent, content),
            Kind::Sequence => self.sequence_item(content),
        }
    }

    fn next_content_line(&mut self) -> FResult<Option<(usize, &'a str)>> {
        loop {
            if self.pos >= self.text.len() {
                return Ok(None);
            }
            let rest = &self.text[self.pos..];
            let (line, next_pos) = match memchr::memchr(b'\n', rest.as_bytes()) {
                Some(i) => (&rest[..i], self.pos + i + 1),
                None => (rest, self.text.len()),
            };
            self.pos = next_pos;

            let line = if line.contains('\r') {
                strip_crlf(line, rest)?
            } else {
                line
            };
            let indent = count_indent(line);
            let content = &line[indent..];
            if content.is_empty() {
                continue;
            }
            if content.as_bytes()[0] == b'\t' {
                return Err(Unsupported::here());
            }
            if content.starts_with('#') {
                continue;
            }
            return Ok(Some((indent, content)));
        }
    }

    fn key_line(&mut self, indent: usize, content: &'a str) -> FResult<()> {
        // Explicit-key form: `? key` with the value on the following
        // `: value` line. pnpm emits this for mapping keys longer than
        // 1024 bytes — the YAML limit for implicit keys — which real
        // lockfiles hit with heavily peer-suffixed snapshot keys.
        if let Some(key) = content.strip_prefix("? ") {
            let ev = inline_scalar(key, FlowContext::Block)?;
            self.queue.push_back(ev);
            self.pending_explicit_value = Some(indent);
            return Ok(());
        }

        let (key_event, rest) = split_key(content)?;
        self.queue.push_back(key_event);

        let value = rest.trim_start_matches(' ');
        if value.is_empty() {
            self.pending_child = Some(indent);
            return Ok(());
        }
        self.value_events(indent, value)
    }

    fn explicit_value_line(&mut self, key_indent: usize, content: &'a str) -> FResult<()> {
        let Some(rest) = content.strip_prefix(": ") else {
            return Err(Unsupported::here());
        };
        if rest.starts_with(' ') {
            return Err(Unsupported::here());
        }
        let value_indent = key_indent + 2;
        if split_key(rest).is_ok() {
            self.queue.push_back(start_event(Kind::Mapping));
            self.stack.push((value_indent, Kind::Mapping));
            return self.key_line(value_indent, rest);
        }
        let ev = inline_scalar(rest, FlowContext::Block)?;
        self.queue.push_back(ev);
        Ok(())
    }

    fn sequence_item(&mut self, content: &'a str) -> FResult<()> {
        let Some(item) = content.strip_prefix("- ") else {
            return Err(Unsupported::here());
        };
        let item = item.trim_start_matches(' ');
        let ev = inline_scalar(item, FlowContext::Block)?;
        self.queue.push_back(ev);
        Ok(())
    }

    fn value_events(&mut self, key_indent: usize, value: &'a str) -> FResult<()> {
        match value.as_bytes()[0] {
            b'{' => self.flow_mapping(value),
            b'[' => self.flow_sequence(value),
            b'>' | b'|' => self.block_scalar(key_indent, value),
            _ => {
                let ev = inline_scalar(value, FlowContext::Block)?;
                self.queue.push_back(ev);
                Ok(())
            }
        }
    }

    fn flow_mapping(&mut self, value: &'a str) -> FResult<()> {
        let inner = value
            .strip_prefix('{')
            .and_then(|v| v.strip_suffix('}'))
            .ok_or_else(Unsupported::here)?;
        self.queue.push_back(Event::MappingStart(0, None));
        for member in split_flow_members(inner)? {
            let member = member.trim_matches(' ');
            if member.is_empty() {
                return Err(Unsupported::here());
            }
            let (key_event, rest) = split_key(member)?;
            let member_value = rest.trim_start_matches(' ');
            if member_value.is_empty() {
                return Err(Unsupported::here());
            }
            self.queue.push_back(key_event);
            self.queue
                .push_back(inline_scalar(member_value, FlowContext::Flow)?);
        }
        self.queue.push_back(Event::MappingEnd);
        Ok(())
    }

    fn flow_sequence(&mut self, value: &'a str) -> FResult<()> {
        let inner = value
            .strip_prefix('[')
            .and_then(|v| v.strip_suffix(']'))
            .ok_or_else(Unsupported::here)?;
        self.queue.push_back(Event::SequenceStart(0, None));
        for member in split_flow_members(inner)? {
            let member = member.trim_matches(' ');
            if member.is_empty() {
                return Err(Unsupported::here());
            }
            self.queue
                .push_back(inline_scalar(member, FlowContext::Flow)?);
        }
        self.queue.push_back(Event::SequenceEnd);
        Ok(())
    }

    fn block_scalar(&mut self, key_indent: usize, value: &'a str) -> FResult<()> {
        #[derive(Clone, Copy)]
        enum Chomp {
            Strip,
            Clip,
            Keep,
        }
        let (literal, chomp) = match value {
            ">" => (false, Chomp::Clip),
            ">-" => (false, Chomp::Strip),
            ">+" => (false, Chomp::Keep),
            "|" => (true, Chomp::Clip),
            "|-" => (true, Chomp::Strip),
            "|+" => (true, Chomp::Keep),
            _ => return Err(Unsupported::here()),
        };

        let mut result = String::new();
        let mut block_indent: Option<usize> = None;
        let mut pending_breaks = 0usize;
        let mut saw_content = false;
        let mut last_content_terminated = false;

        loop {
            let rest = &self.text[self.pos..];
            if rest.is_empty() {
                break;
            }
            let (line, next_pos, terminated) = match memchr::memchr(b'\n', rest.as_bytes()) {
                Some(i) => (&rest[..i], self.pos + i + 1, true),
                None => (rest, self.text.len(), false),
            };
            let line = if line.contains('\r') {
                strip_crlf(line, rest)?
            } else {
                line
            };
            if line.contains('\t') {
                return Err(Unsupported::here());
            }
            let indent = count_indent(line);
            let content = &line[indent..];

            if content.is_empty() {
                if !saw_content {
                    return Err(Unsupported::here());
                }
                if block_indent.is_some_and(|indent| line.len() > indent) {
                    return Err(Unsupported::here());
                }
                if terminated {
                    pending_breaks += 1;
                }
                self.pos = next_pos;
                continue;
            }
            if indent <= key_indent {
                break;
            }
            let expected = *block_indent.get_or_insert(indent);
            if indent < expected || (indent > expected && !literal) {
                return Err(Unsupported::here());
            }
            let text = &line[expected..];
            if literal && text.ends_with(' ') {
                return Err(Unsupported::here());
            }
            if saw_content {
                if literal {
                    for _ in 0..=pending_breaks {
                        result.push('\n');
                    }
                } else if pending_breaks > 0 {
                    for _ in 0..pending_breaks {
                        result.push('\n');
                    }
                } else {
                    result.push(' ');
                }
            }
            pending_breaks = 0;
            result.push_str(text);
            saw_content = true;
            last_content_terminated = terminated;
            self.pos = next_pos;
        }

        if !saw_content {
            return Err(Unsupported::here());
        }
        match chomp {
            Chomp::Strip => {}
            Chomp::Clip => {
                if last_content_terminated {
                    result.push('\n');
                }
            }
            Chomp::Keep => {
                if last_content_terminated {
                    result.push('\n');
                }
                for _ in 0..pending_breaks {
                    result.push('\n');
                }
            }
        }
        let style = if literal {
            ScalarStyle::Literal
        } else {
            ScalarStyle::Folded
        };
        self.queue
            .push_back(Event::Scalar(Cow::Owned(result), style, 0, None));
        Ok(())
    }
}

fn strip_crlf<'a>(line: &'a str, rest: &str) -> FResult<&'a str> {
    if rest.as_bytes().get(line.len()) != Some(&b'\n') {
        return Err(Unsupported::here());
    }
    let line = line.strip_suffix('\r').ok_or_else(Unsupported::here)?;
    if line.contains('\r') {
        return Err(Unsupported::here());
    }
    Ok(line)
}

fn count_indent(line: &str) -> usize {
    line.as_bytes().iter().take_while(|&&b| b == b' ').count()
}

fn is_document_marker(content: &str) -> bool {
    content == "---"
        || content == "..."
        || content.starts_with("--- ")
        || content.starts_with("... ")
}

fn is_sequence_item(content: &str) -> bool {
    content.starts_with("- ")
}

fn null_scalar() -> Event<'static> {
    // The null scalar for a key with no value.
    Event::Scalar(Cow::Borrowed("~"), ScalarStyle::Plain, 0, None)
}

fn start_event(kind: Kind) -> Event<'static> {
    match kind {
        Kind::Mapping => Event::MappingStart(0, None),
        Kind::Sequence => Event::SequenceStart(0, None),
    }
}

fn end_event(kind: Kind) -> Event<'static> {
    match kind {
        Kind::Mapping => Event::MappingEnd,
        Kind::Sequence => Event::SequenceEnd,
    }
}

fn split_key(content: &str) -> FResult<(Event<'_>, &str)> {
    if content.is_empty() {
        return Err(Unsupported::here());
    }
    match content.as_bytes()[0] {
        b'\'' => {
            let (event, rest) = single_quoted(content)?;
            let rest = rest.strip_prefix(':').ok_or_else(Unsupported::here)?;
            if !rest.is_empty() && !rest.starts_with(' ') {
                return Err(Unsupported::here());
            }
            Ok((event, rest))
        }
        b'"' => {
            let (event, rest) = double_quoted(content)?;
            let rest = rest.strip_prefix(':').ok_or_else(Unsupported::here)?;
            if !rest.is_empty() && !rest.starts_with(' ') {
                return Err(Unsupported::here());
            }
            Ok((event, rest))
        }
        _ => {
            let bytes = content.as_bytes();
            let mut search_from = 0;
            loop {
                let Some(i) = memchr::memchr(b':', &bytes[search_from..]) else {
                    return Err(Unsupported::here());
                };
                let colon = search_from + i;
                if colon + 1 == bytes.len() || bytes[colon + 1] == b' ' {
                    let key = &content[..colon];
                    plain_scalar_check(key, FlowContext::Block)?;
                    return Ok((
                        Event::Scalar(Cow::Borrowed(key), ScalarStyle::Plain, 0, None),
                        &content[colon + 1..],
                    ));
                }
                search_from = colon + 1;
            }
        }
    }
}

enum FlowContext {
    Block,
    Flow,
}

fn inline_scalar(value: &str, ctx: FlowContext) -> FResult<Event<'_>> {
    if value.is_empty() {
        return Err(Unsupported::here());
    }
    match value.as_bytes()[0] {
        b'\'' => {
            let (event, rest) = single_quoted(value)?;
            if !rest.trim_matches(' ').is_empty() {
                return Err(Unsupported::here());
            }
            Ok(event)
        }
        b'"' => {
            let (event, rest) = double_quoted(value)?;
            if !rest.trim_matches(' ').is_empty() {
                return Err(Unsupported::here());
            }
            Ok(event)
        }
        _ => {
            let value = value.trim_end_matches(' ');
            plain_scalar_check(value, ctx)?;
            Ok(Event::Scalar(
                Cow::Borrowed(value),
                ScalarStyle::Plain,
                0,
                None,
            ))
        }
    }
}

fn plain_scalar_check(value: &str, ctx: FlowContext) -> FResult<()> {
    if value.is_empty() {
        return Err(Unsupported::here());
    }
    let bytes = value.as_bytes();
    match bytes[0] {
        b'!' | b'&' | b'*' | b'|' | b'>' | b'%' | b'@' | b'`' | b'\'' | b'"' | b'{' | b'}'
        | b'[' | b']' | b',' | b'#' => return Err(Unsupported::here()),
        b'-' | b'?' | b':' if bytes.len() == 1 || bytes[1] == b' ' => {
            return Err(Unsupported::here());
        }
        _ => {}
    }
    if bytes.contains(&b'\t') {
        return Err(Unsupported::here());
    }
    if value.ends_with(':') || value.contains(": ") || value.contains(" #") {
        return Err(Unsupported::here());
    }
    if matches!(ctx, FlowContext::Flow)
        && bytes
            .iter()
            .any(|b| matches!(b, b'{' | b'}' | b'[' | b']' | b','))
    {
        return Err(Unsupported::here());
    }
    Ok(())
}

fn single_quoted(s: &str) -> FResult<(Event<'_>, &str)> {
    let inner = &s[1..];
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut has_escape = false;
    loop {
        let Some(q) = memchr::memchr(b'\'', &bytes[i..]) else {
            return Err(Unsupported::here());
        };
        let q = i + q;
        if bytes.get(q + 1) == Some(&b'\'') {
            has_escape = true;
            i = q + 2;
            continue;
        }
        let raw = &inner[..q];
        if raw.contains('\t') {
            return Err(Unsupported::here());
        }
        let value = if has_escape {
            Cow::Owned(raw.replace("''", "'"))
        } else {
            Cow::Borrowed(raw)
        };
        return Ok((
            Event::Scalar(value, ScalarStyle::SingleQuoted, 0, None),
            &inner[q + 1..],
        ));
    }
}

fn double_quoted(s: &str) -> FResult<(Event<'_>, &str)> {
    let inner = &s[1..];
    let bytes = inner.as_bytes();
    let Some(q) = memchr::memchr(b'"', bytes) else {
        return Err(Unsupported::here());
    };
    let raw = &inner[..q];
    if raw.contains('\\') || raw.contains('\t') {
        return Err(Unsupported::here());
    }
    Ok((
        Event::Scalar(Cow::Borrowed(raw), ScalarStyle::DoubleQuoted, 0, None),
        &inner[q + 1..],
    ))
}

fn split_flow_members(inner: &str) -> FResult<Vec<&str>> {
    let inner = inner.trim_matches(' ');
    let mut members = Vec::new();
    if inner.is_empty() {
        return Ok(members);
    }
    let bytes = inner.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                loop {
                    let Some(q) = memchr::memchr(b'\'', &bytes[i..]) else {
                        return Err(Unsupported::here());
                    };
                    i += q;
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                }
            }
            b'"' => {
                i += 1;
                let Some(q) = memchr::memchr(b'"', &bytes[i..]) else {
                    return Err(Unsupported::here());
                };
                if bytes[i..i + q].contains(&b'\\') {
                    return Err(Unsupported::here());
                }
                i += q + 1;
            }
            b'{' | b'[' => return Err(Unsupported::here()),
            b',' => {
                members.push(&inner[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    members.push(&inner[start..]);
    Ok(members)
}
