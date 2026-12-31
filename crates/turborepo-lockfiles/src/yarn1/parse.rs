use std::borrow::Cow;

use super::{Entry, Error, Map};

const MAX_DEPTH: usize = 64;
const VALUE_COST: usize = 32;
const EXPANSION_BUDGET_FACTOR: usize = 32;

const PSEUDO_FIRST_EXCLUDED: &[u8] = b"\r\n\t ?:,][{}#&*!|>'\"%@`-";
const PSEUDO_TAIL_EXCLUDED: &[u8] = b"\r\n\t,][{}:#\"'";

pub(super) fn parse(input: &str) -> Result<Map<String, Entry>, Error> {
    let mut parser = Parser::new(input);
    match parser.parse_document() {
        Ok(entries) => Ok(entries),
        Err(Fail::Budget) => Err(parser.budget_error()),
        Err(Fail::Entry(message)) => Err(Error::InvalidEntry(message)),
        Err(Fail::Syntax) => Err(match parser.budget.refusal {
            Some(refusal) => refusal.error(),
            None => Error::SymlParse(parser.syntax_message()),
        }),
    }
}

#[derive(Debug, Clone)]
enum Fail {
    Syntax,
    Budget,
    Entry(String),
}

type PResult<T> = Result<T, Fail>;

#[derive(Debug, Clone, Copy)]
enum Refusal {
    Nesting,
    Expansion { spent: usize, limit: usize },
}

impl Refusal {
    fn error(self) -> Error {
        match self {
            Refusal::Nesting => Error::Nests {
                max_depth: MAX_DEPTH,
            },
            Refusal::Expansion { spent, limit } => Error::Expands { spent, limit },
        }
    }
}

struct Budget {
    limit: usize,
    spent: usize,
    refusal: Option<Refusal>,
}

impl Budget {
    fn of(input: &str) -> Self {
        Self {
            limit: input.len().saturating_mul(EXPANSION_BUDGET_FACTOR),
            spent: 0,
            refusal: None,
        }
    }

    fn nest(&mut self, level: usize) -> bool {
        if level < MAX_DEPTH {
            return true;
        }
        if self.refusal.is_none() {
            self.refusal = Some(Refusal::Nesting);
        }
        false
    }

    fn charge(&mut self, bytes: usize) -> bool {
        let spent = self.spent.saturating_add(bytes);
        self.spent = spent;
        if spent <= self.limit {
            return true;
        }
        if self.refusal.is_none() {
            self.refusal = Some(Refusal::Expansion {
                spent,
                limit: self.limit,
            });
        }
        false
    }
}

struct Parser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
    budget: Budget,
    in_array: usize,
    eof_relaxation: bool,
    used_eof_relaxation: bool,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
            budget: Budget::of(input),
            in_array: 0,
            eof_relaxation: !input.as_bytes().iter().any(|b| *b == b'\r' || *b == b'\t'),
            used_eof_relaxation: false,
        }
    }

    fn budget_error(&self) -> Error {
        match self.budget.refusal {
            Some(refusal) => refusal.error(),
            None => Error::Expands {
                spent: self.budget.spent,
                limit: self.budget.limit,
            },
        }
    }

    fn syntax_message(&self) -> String {
        let rest = &self.input[self.pos.min(self.input.len())..];
        format!("Parsing Error: Error {{ input: {rest:?}, code: Eof }}")
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, at: usize) -> Option<u8> {
        self.bytes.get(at).copied()
    }

    fn starts_with(&self, needle: &[u8]) -> bool {
        self.bytes
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(needle))
    }

    fn char_len_at(&self, at: usize) -> usize {
        let Some(&b) = self.bytes.get(at) else {
            return 0;
        };
        if b < 0x80 {
            return 1;
        }
        self.input[at..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1)
    }

    fn eat_char(&mut self, expected: u8) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_space1(&mut self) -> bool {
        let start = self.pos;
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn eat_indent(&mut self, level: usize) -> bool {
        let count = level.saturating_mul(2);
        let Some(slice) = self.bytes.get(self.pos..self.pos + count) else {
            return false;
        };
        if slice.iter().all(|&b| b == b' ') {
            self.pos += count;
            true
        } else {
            false
        }
    }

    fn eol_len_at(&self, at: usize) -> Option<usize> {
        match (self.peek_at(at)?, self.peek_at(at + 1)) {
            (b'\r', Some(b'\n')) => Some(2),
            (b'\r', _) | (b'\n', _) => Some(1),
            _ => None,
        }
    }

    fn eat_eol(&mut self) -> bool {
        let Some(len) = self.eol_len_at(self.pos) else {
            return false;
        };
        self.pos += len;
        true
    }

    fn eat_eol_any(&mut self) -> bool {
        if !self.eat_eol() {
            return false;
        }
        loop {
            let save = self.pos;
            let _ = self.eat_space1();
            if !self.eat_eol() {
                self.pos = save;
                break;
            }
        }
        true
    }

    fn eat_terminating_eols(&mut self, level: usize, can_eof: bool) -> bool {
        if self.pos == self.bytes.len() {
            let ok = can_eof && self.eof_relaxation && self.in_array == 0 && matches!(level, 1 | 2);
            if ok {
                self.used_eof_relaxation = true;
            }
            return ok;
        }
        self.eat_eol_any()
    }

    fn starts_array_head(&self, level: usize) -> bool {
        let Some(eol_len) = self.eol_len_at(self.pos) else {
            return false;
        };
        let mut p = self.pos + eol_len;
        let indent = (level + 1).saturating_mul(2);
        let Some(spaces) = self.bytes.get(p..p + indent) else {
            return false;
        };
        if !spaces.iter().all(|&b| b == b' ') {
            return false;
        }
        p += indent;
        if self.peek_at(p) != Some(b'-') {
            return false;
        }
        p += 1;
        matches!(self.peek_at(p), Some(b' ' | b'\t'))
    }

    fn parse_blank_or_comment(&mut self, allow_eof: bool) -> bool {
        let start = self.pos;
        let mut i = start;
        while matches!(self.peek_at(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        let mut content = i > start;
        if self.peek_at(i) == Some(b'#') {
            content = true;
            i += 1;
            while let Some(b) = self.peek_at(i) {
                if matches!(b, b'\r' | b'\n') {
                    break;
                }
                i += 1;
            }
        }
        if i == self.bytes.len() {
            if !content || !allow_eof {
                return false;
            }
            self.pos = i;
            self.used_eof_relaxation = true;
            return true;
        }
        if !matches!(self.peek_at(i), Some(b'\r' | b'\n')) {
            return false;
        }
        self.pos = i;
        let _ = self.eat_eol_any();
        true
    }

    fn parse_quoted(&mut self, capture: bool) -> Option<RawStr<'a>> {
        let start = self.pos;
        let input = self.input;
        if self.peek() != Some(b'"') {
            return None;
        }
        if self.peek_at(start + 1) == Some(b'"') {
            self.pos = start + 2;
            return Some(RawStr {
                text: capture.then_some(Cow::Borrowed("")),
                len: 0,
            });
        }
        let inner_start = start + 1;
        let mut i = inner_start;
        let mut len = 0;
        let mut owned: Option<String> = None;
        let mut segment_start = inner_start;
        loop {
            let Some(&b) = self.bytes.get(i) else {
                self.pos = start;
                return None;
            };
            match b {
                b'"' => {
                    len += i - segment_start;
                    let text = if capture {
                        if let Some(mut out) = owned.take() {
                            out.push_str(&input[segment_start..i]);
                            Some(Cow::Owned(out))
                        } else {
                            Some(Cow::Borrowed(&input[inner_start..i]))
                        }
                    } else {
                        None
                    };
                    self.pos = i + 1;
                    return Some(RawStr { text, len });
                }
                b'\\' => {
                    if capture {
                        let out = owned.get_or_insert_with(String::new);
                        out.push_str(&input[segment_start..i]);
                    }
                    len += i - segment_start;
                    let decoded = match self.bytes.get(i + 1).copied()? {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        _ => {
                            self.pos = start;
                            return None;
                        }
                    };
                    if let Some(out) = owned.as_mut() {
                        out.push(decoded);
                    }
                    len += 1;
                    i += 2;
                    segment_start = i;
                }
                _ => i += 1,
            }
        }
    }

    fn parse_pseudostring(&mut self, capture: bool) -> Option<RawStr<'a>> {
        let start = self.pos;
        let input = self.input;
        let first = self.peek()?;
        if first < 0x80 && PSEUDO_FIRST_EXCLUDED.contains(&first) {
            return None;
        }
        self.pos += self.char_len_at(self.pos).max(1);
        while let Some(b) = self.peek() {
            if b == b' ' || b == b'\t' {
                let mut probe = self.pos;
                while matches!(self.peek_at(probe), Some(b' ' | b'\t')) {
                    probe += 1;
                }
                let Some(next) = self.peek_at(probe) else {
                    break;
                };
                if next < 0x80 && PSEUDO_TAIL_EXCLUDED.contains(&next) {
                    break;
                }
                self.pos = probe + self.char_len_at(probe).max(1);
                continue;
            }
            if b < 0x80 && PSEUDO_TAIL_EXCLUDED.contains(&b) {
                break;
            }
            self.pos += self.char_len_at(self.pos).max(1);
        }
        let raw = input[start..self.pos].trim_matches(' ');
        Some(RawStr {
            text: capture.then_some(Cow::Borrowed(raw)),
            len: raw.len(),
        })
    }

    fn parse_legacy_token(&mut self, capture: bool) -> Option<RawStr<'a>> {
        let start = self.pos;
        let input = self.input;
        if self.starts_with(b"--") {
            self.pos += 2;
        }
        let first = self.peek()?;
        if !(first.is_ascii_alphanumeric() || first == b'/') {
            self.pos = start;
            return None;
        }
        self.pos += 1;
        while let Some(b) = self.peek() {
            if b < 0x80 && matches!(b, b'\r' | b'\n' | b'\t' | b' ' | b':' | b',') {
                break;
            }
            self.pos += self.char_len_at(self.pos).max(1);
        }
        let raw = &input[start..self.pos];
        Some(RawStr {
            text: capture.then_some(Cow::Borrowed(raw)),
            len: raw.len(),
        })
    }

    fn parse_name(&mut self) -> Option<RawStr<'a>> {
        if self.peek() == Some(b'"') {
            self.parse_quoted(true)
        } else {
            self.parse_pseudostring(true)
        }
    }

    fn parse_legacy_name(&mut self) -> Option<RawStr<'a>> {
        if self.peek() == Some(b'"') {
            self.parse_quoted(true)
        } else {
            self.parse_legacy_token(true)
        }
    }

    fn parse_wrapped_colon(&mut self) -> bool {
        let save = self.pos;
        let _ = self.eat_space1();
        if !self.eat_char(b':') {
            self.pos = save;
            return false;
        }
        let _ = self.eat_space1();
        true
    }

    fn parse_colon_literal(&mut self, capture: bool) -> Option<Literal<'a>> {
        if self.starts_with(b"null") {
            self.pos += 4;
            return Some(Literal {
                kind: ScalarKind::Null,
                text: None,
                cost: VALUE_COST,
            });
        }
        if self.starts_with(b"true") {
            self.pos += 4;
            return Some(Literal {
                kind: ScalarKind::Bool(true),
                text: None,
                cost: VALUE_COST,
            });
        }
        if self.starts_with(b"false") {
            self.pos += 5;
            return Some(Literal {
                kind: ScalarKind::Bool(false),
                text: None,
                cost: VALUE_COST,
            });
        }
        if self.peek() == Some(b'"') {
            let raw = self.parse_quoted(capture)?;
            return Some(Literal {
                kind: ScalarKind::Str,
                text: raw.text,
                cost: VALUE_COST + raw.len,
            });
        }
        let raw = self.parse_pseudostring(capture)?;
        Some(Literal {
            kind: ScalarKind::Str,
            text: raw.text,
            cost: VALUE_COST + raw.len,
        })
    }

    fn parse_legacy_literal(&mut self, capture: bool) -> Option<Literal<'a>> {
        if self.starts_with(b"null") {
            self.pos += 4;
            return Some(Literal {
                kind: ScalarKind::Null,
                text: None,
                cost: VALUE_COST,
            });
        }
        if self.peek() == Some(b'"') {
            let raw = self.parse_quoted(capture)?;
            return Some(Literal {
                kind: ScalarKind::Str,
                text: raw.text,
                cost: VALUE_COST + raw.len,
            });
        }
        let raw = self.parse_legacy_token(capture)?;
        Some(Literal {
            kind: ScalarKind::Str,
            text: raw.text,
            cost: VALUE_COST + raw.len,
        })
    }

    fn parse_multikey_keys(&mut self, first: Cow<'a, str>) -> Option<Keys<'a>> {
        let start = self.pos;
        let mut keys = Vec::with_capacity(2);
        keys.push(first);
        loop {
            let save = self.pos;
            let _ = self.eat_space1();
            if !self.eat_char(b',') {
                self.pos = save;
                break;
            }
            let _ = self.eat_space1();
            match self.parse_legacy_name() {
                Some(raw) => keys.push(raw.into_cow()),
                None => {
                    self.pos = save;
                    break;
                }
            }
        }
        if keys.len() < 2 {
            self.pos = start;
            return None;
        }
        Some(Keys::Many(keys))
    }

    fn parse_property_head(&mut self, level: usize) -> Option<Head<'a>> {
        let start = self.pos;
        if self.parse_blank_or_comment(self.eof_relaxation && self.in_array == 0 && level <= 2) {
            return Some(Head::Skip);
        }
        if !self.eat_indent(level) {
            self.pos = start;
            return None;
        }
        let key_start = self.pos;

        if let Some(raw) = self.parse_name()
            && self.parse_wrapped_colon()
        {
            return Some(Head::Colon(Keys::One(raw.into_cow())));
        }
        self.pos = key_start;

        let key = self.parse_legacy_name()?.into_cow();
        let after_key = self.pos;

        let _ = self.eat_space1();
        let after_space = self.pos;
        if self.eat_char(b':') {
            let _ = self.eat_space1();
            return Some(Head::Colon(Keys::One(key)));
        }
        if after_space > after_key
            && let Some(lit) = self.parse_legacy_literal(true)
        {
            let cost = lit.cost;
            let can_eof = matches!(lit.kind, ScalarKind::Str);
            if self.eat_terminating_eols(level, can_eof) {
                let value = ValueExpr::Scalar {
                    kind: lit.kind,
                    text: lit.text,
                    cost,
                };
                return Some(Head::Legacy { key, value });
            }
        }
        self.pos = after_key;
        if let Some(keys) = self.parse_multikey_keys(key)
            && self.parse_wrapped_colon()
        {
            return Some(Head::Colon(keys));
        }
        self.pos = start;
        None
    }

    fn charge_multikey(&mut self, extra: usize, value_cost: usize) -> PResult<()> {
        if extra == 0 {
            return Ok(());
        }
        let bytes = extra.saturating_mul(VALUE_COST.saturating_add(value_cost));
        if self.budget.charge(bytes) {
            Ok(())
        } else {
            Err(Fail::Budget)
        }
    }

    fn parse_array_items(&mut self, level: usize) -> PResult<ArrayResult> {
        let mut total = VALUE_COST;
        let mut len = 0;
        loop {
            let save = self.pos;
            if !self.eat_indent(level) {
                self.pos = save;
                break;
            }
            if !self.eat_char(b'-') || !self.eat_space1() {
                self.pos = save;
                break;
            }
            match self.parse_expression_value(level, false, false) {
                Ok(value) => {
                    total += value.cost();
                    len += 1;
                }
                Err(Fail::Syntax) => {
                    self.pos = save;
                    break;
                }
                Err(Fail::Budget) => return Err(Fail::Budget),
                Err(Fail::Entry(message)) => return Err(Fail::Entry(message)),
            }
        }
        Ok(ArrayResult { cost: total, len })
    }

    fn parse_expression_generic(&mut self, level: usize) -> PResult<usize> {
        Ok(self.parse_expression_value(level, false, false)?.cost())
    }

    fn parse_expression_value(
        &mut self,
        level: usize,
        want_text: bool,
        want_map: bool,
    ) -> PResult<ValueExpr<'a>> {
        if !self.budget.nest(level) {
            return Err(Fail::Budget);
        }
        if self.starts_array_head(level) {
            let _ = self.eat_eol_any();
            self.in_array += 1;
            let array = self.parse_array_items(level + 1);
            self.in_array -= 1;
            let array = array?;
            return Ok(ValueExpr::Array { cost: array.cost });
        }
        if self.eat_eol() {
            let (cost, parsed) = if want_map {
                let (cost, map) = self.parse_object_capture(level + 1)?;
                (cost, Some(map))
            } else {
                (self.parse_object_generic(level + 1)?, None)
            };
            return Ok(ValueExpr::Map { cost, parsed });
        }
        let lit = self.parse_colon_literal(want_text).ok_or(Fail::Syntax)?;
        let can_eof = matches!(lit.kind, ScalarKind::Str);
        if !self.eat_terminating_eols(level, can_eof) {
            return Err(Fail::Syntax);
        }
        Ok(ValueExpr::Scalar {
            kind: lit.kind,
            text: lit.text,
            cost: lit.cost,
        })
    }

    fn parse_top_expression(&mut self, level: usize) -> PResult<TopExpression<'a>> {
        if !self.budget.nest(level) {
            return Err(Fail::Budget);
        }
        if self.starts_array_head(level) {
            let _ = self.eat_eol_any();
            self.in_array += 1;
            let array = self.parse_array_items(level + 1);
            self.in_array -= 1;
            let array = array?;
            return Ok(TopExpression::array(array.cost, array.len));
        }
        if self.eat_eol() {
            let (raw, cost) = self.parse_entry_object(level + 1)?;
            return Ok(TopExpression::object(raw, cost));
        }
        let lit = self.parse_colon_literal(true).ok_or(Fail::Syntax)?;
        let can_eof = matches!(lit.kind, ScalarKind::Str);
        if !self.eat_terminating_eols(level, can_eof) {
            return Err(Fail::Syntax);
        }
        Ok(TopExpression::scalar(lit))
    }

    fn parse_entry_object(&mut self, level: usize) -> PResult<(RawEntry, usize)> {
        let mut raw = RawEntry::default();
        let mut costs = EntryCost::new();
        loop {
            let statement_start = self.pos;
            let Some(head) = self.parse_property_head(level) else {
                self.pos = statement_start;
                break;
            };
            match head {
                Head::Skip => continue,
                Head::Legacy { key, value } => {
                    apply_entry_key(&mut raw, &mut costs, &key, value);
                }
                Head::Colon(keys) => {
                    let (want_text, want_map) = keys.targets();
                    match self.parse_expression_value(level, want_text, want_map) {
                        Ok(value) => {
                            let value_cost = value.cost();
                            if keys.len() > 1 {
                                self.charge_multikey(keys.len() - 1, value_cost)?;
                            }
                            apply_entry_keys(&mut raw, &mut costs, keys, value);
                        }
                        Err(Fail::Syntax) => {
                            self.pos = statement_start;
                            break;
                        }
                        Err(Fail::Budget) => return Err(Fail::Budget),
                        Err(Fail::Entry(message)) => return Err(Fail::Entry(message)),
                    }
                }
            }
        }
        Ok((raw, costs.total))
    }

    fn parse_object_generic(&mut self, level: usize) -> PResult<usize> {
        let mut object = CostObject::new();
        loop {
            let statement_start = self.pos;
            let Some(head) = self.parse_property_head(level) else {
                self.pos = statement_start;
                break;
            };
            match head {
                Head::Skip => continue,
                Head::Legacy { key, value } => {
                    object.set(key.into_owned(), value.cost());
                }
                Head::Colon(keys) => match self.parse_expression_generic(level) {
                    Ok(cost) => {
                        if keys.len() > 1 {
                            self.charge_multikey(keys.len() - 1, cost)?;
                        }
                        for key in keys.into_iter() {
                            object.set(key.into_owned(), cost);
                        }
                    }
                    Err(Fail::Syntax) => {
                        self.pos = statement_start;
                        break;
                    }
                    Err(Fail::Budget) => return Err(Fail::Budget),
                    Err(Fail::Entry(message)) => return Err(Fail::Entry(message)),
                },
            }
        }
        Ok(object.total)
    }

    fn parse_object_capture(&mut self, level: usize) -> PResult<(usize, ParsedMap)> {
        let mut map = ParsedMap::new();
        loop {
            let statement_start = self.pos;
            let Some(head) = self.parse_property_head(level) else {
                self.pos = statement_start;
                break;
            };
            match head {
                Head::Skip => continue,
                Head::Legacy { key, value } => {
                    let (scalar, cost) = value.into_map_value();
                    map.set(key.into_owned(), scalar, cost);
                }
                Head::Colon(keys) => match self.parse_expression_value(level, true, false) {
                    Ok(value) => {
                        let value_cost = value.cost();
                        if keys.len() > 1 {
                            self.charge_multikey(keys.len() - 1, value_cost)?;
                        }
                        match keys {
                            Keys::One(key) => {
                                let (scalar, cost) = value.into_map_value();
                                map.set(key.into_owned(), scalar, cost);
                            }
                            Keys::Many(mut keys) => {
                                if let Some(last) = keys.pop() {
                                    for key in keys {
                                        let (scalar, cost) = value.clone().into_map_value();
                                        map.set(key.into_owned(), scalar, cost);
                                    }
                                    let (scalar, cost) = value.into_map_value();
                                    map.set(last.into_owned(), scalar, cost);
                                }
                            }
                        }
                    }
                    Err(Fail::Syntax) => {
                        self.pos = statement_start;
                        break;
                    }
                    Err(Fail::Budget) => return Err(Fail::Budget),
                    Err(Fail::Entry(message)) => return Err(Fail::Entry(message)),
                },
            }
        }
        let cost = map.cost;
        Ok((cost, map))
    }

    fn parse_document(&mut self) -> PResult<Map<String, Entry>> {
        let mut entries: Map<String, Entry> = Map::new();
        let mut errors: Map<String, (usize, String)> = Map::new();
        let mut sequence = 0usize;
        loop {
            let statement_start = self.pos;
            let Some(head) = self.parse_property_head(0) else {
                self.pos = statement_start;
                break;
            };
            match head {
                Head::Skip => continue,
                Head::Legacy { key, value } => {
                    let message = format!(
                        "invalid type: {}, expected struct Entry",
                        value.unexpected()
                    );
                    sequence += 1;
                    let key = key.into_owned();
                    entries.remove(&key);
                    errors.insert(key, (sequence, message));
                }
                Head::Colon(keys) => match self.parse_top_expression(0) {
                    Ok(expression) => {
                        if keys.len() > 1 {
                            self.charge_multikey(keys.len() - 1, expression.cost)?;
                        }
                        sequence += 1;
                        let result = if let Some(raw) = expression.raw {
                            validate_entry(raw)
                        } else if let Some(lit) = expression.scalar {
                            let value = lit.into_scalar();
                            Err(format!(
                                "invalid type: {}, expected struct Entry",
                                value.unexpected()
                            ))
                        } else {
                            Err(format!(
                                "invalid length {}, expected struct Entry with 8 elements",
                                expression.len
                            ))
                        };
                        insert_top(&mut entries, &mut errors, keys, result, sequence);
                    }
                    Err(Fail::Syntax) => {
                        self.pos = statement_start;
                        break;
                    }
                    Err(Fail::Budget) => return Err(Fail::Budget),
                    Err(Fail::Entry(message)) => return Err(Fail::Entry(message)),
                },
            }
        }
        if self.pos != self.bytes.len() {
            return Err(Fail::Syntax);
        }
        if !errors.is_empty() && self.used_eof_relaxation {
            return Err(Fail::Syntax);
        }
        if let Some((_, message)) = errors.values().min_by_key(|(sequence, _)| *sequence) {
            return Err(Fail::Entry(message.clone()));
        }
        Ok(entries)
    }
}

struct ArrayResult {
    cost: usize,
    len: usize,
}

struct RawStr<'a> {
    text: Option<Cow<'a, str>>,
    len: usize,
}

impl<'a> RawStr<'a> {
    fn into_cow(self) -> Cow<'a, str> {
        self.text.unwrap_or(Cow::Borrowed(""))
    }
}

#[derive(Debug, Clone, Copy)]
enum ScalarKind {
    Null,
    Bool(bool),
    Str,
}

struct Literal<'a> {
    kind: ScalarKind,
    text: Option<Cow<'a, str>>,
    cost: usize,
}

impl<'a> Literal<'a> {
    fn into_scalar(self) -> ScalarValue {
        match self.kind {
            ScalarKind::Null => ScalarValue::Null,
            ScalarKind::Bool(b) => ScalarValue::Bool(b),
            ScalarKind::Str => {
                ScalarValue::Str(self.text.unwrap_or(Cow::Borrowed("")).into_owned())
            }
        }
    }
}

#[derive(Debug, Clone)]
enum ScalarValue {
    Null,
    Bool(bool),
    Str(String),
    Array,
    Map,
}

impl ScalarValue {
    fn unexpected(&self) -> String {
        match self {
            ScalarValue::Null => String::from("null"),
            ScalarValue::Bool(b) => format!("boolean `{b}`"),
            ScalarValue::Str(s) => format!("string {s:?}"),
            ScalarValue::Array => String::from("sequence"),
            ScalarValue::Map => String::from("map"),
        }
    }
}

#[derive(Debug, Clone)]
enum ValueExpr<'a> {
    Scalar {
        kind: ScalarKind,
        text: Option<Cow<'a, str>>,
        cost: usize,
    },
    Map {
        cost: usize,
        parsed: Option<ParsedMap>,
    },
    Array {
        cost: usize,
    },
}

impl<'a> ValueExpr<'a> {
    fn cost(&self) -> usize {
        match self {
            ValueExpr::Scalar { cost, .. }
            | ValueExpr::Map { cost, .. }
            | ValueExpr::Array { cost } => *cost,
        }
    }

    fn into_scalar(self) -> ScalarValue {
        match self {
            ValueExpr::Scalar { kind, text, .. } => match kind {
                ScalarKind::Null => ScalarValue::Null,
                ScalarKind::Bool(b) => ScalarValue::Bool(b),
                ScalarKind::Str => ScalarValue::Str(text.unwrap_or(Cow::Borrowed("")).into_owned()),
            },
            ValueExpr::Map { .. } => ScalarValue::Map,
            ValueExpr::Array { .. } => ScalarValue::Array,
        }
    }

    fn into_map_value(self) -> (ScalarValue, usize) {
        let cost = self.cost();
        (self.into_scalar(), cost)
    }

    fn unexpected(&self) -> String {
        match self {
            ValueExpr::Scalar { kind, text, .. } => match kind {
                ScalarKind::Null => String::from("null"),
                ScalarKind::Bool(b) => format!("boolean `{b}`"),
                ScalarKind::Str => match text {
                    Some(value) => format!("string {value:?}"),
                    None => String::from("string"),
                },
            },
            ValueExpr::Map { .. } => String::from("map"),
            ValueExpr::Array { .. } => String::from("sequence"),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ParsedMap {
    cost: usize,
    strings: Map<String, String>,
    other: Option<Map<String, (ScalarValue, usize)>>,
}

impl ParsedMap {
    fn new() -> Self {
        Self {
            cost: VALUE_COST,
            strings: Map::new(),
            other: None,
        }
    }

    fn set(&mut self, key: String, value: ScalarValue, cost: usize) {
        if matches!(value, ScalarValue::Str(_)) && self.other.as_ref().is_none_or(Map::is_empty) {
            let key_len = key.len();
            if let ScalarValue::Str(text) = value {
                let new_len = text.len();
                if let Some(old) = self.strings.insert(key, text) {
                    self.cost = self.cost - VALUE_COST - old.len() + VALUE_COST + new_len;
                } else {
                    self.cost += key_len + VALUE_COST + new_len;
                }
            }
            return;
        }
        self.set_slow(key, value, cost);
    }

    fn set_slow(&mut self, key: String, value: ScalarValue, cost: usize) {
        let key_len = key.len();
        let prev = if let Some(old) = self.strings.remove(&key) {
            Some(VALUE_COST + old.len())
        } else if let Some(other) = self.other.as_mut() {
            other.remove(&key).map(|(_, cost)| cost)
        } else {
            None
        };
        if let Some(prev) = prev {
            self.cost -= key_len + prev;
        }
        match value {
            ScalarValue::Str(s) => {
                self.cost += key_len + VALUE_COST + s.len();
                self.strings.insert(key, s);
            }
            other_value => {
                self.cost += key_len + cost;
                self.other
                    .get_or_insert_with(Map::new)
                    .insert(key, (other_value, cost));
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Keys<'a> {
    One(Cow<'a, str>),
    Many(Vec<Cow<'a, str>>),
}

enum KeysIntoIter<'a> {
    One(Option<Cow<'a, str>>),
    Many(std::vec::IntoIter<Cow<'a, str>>),
}

impl<'a> Iterator for KeysIntoIter<'a> {
    type Item = Cow<'a, str>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            KeysIntoIter::One(key) => key.take(),
            KeysIntoIter::Many(iter) => iter.next(),
        }
    }
}

impl<'a> Keys<'a> {
    fn len(&self) -> usize {
        match self {
            Keys::One(_) => 1,
            Keys::Many(keys) => keys.len(),
        }
    }

    fn into_iter(self) -> KeysIntoIter<'a> {
        match self {
            Keys::One(key) => KeysIntoIter::One(Some(key)),
            Keys::Many(keys) => KeysIntoIter::Many(keys.into_iter()),
        }
    }

    fn targets(&self) -> (bool, bool) {
        let mut want_text = false;
        let mut want_map = false;
        match self {
            Keys::One(key) => update_target(key, &mut want_text, &mut want_map),
            Keys::Many(keys) => {
                for key in keys {
                    update_target(key, &mut want_text, &mut want_map);
                }
            }
        }
        (want_text, want_map)
    }
}

fn update_target(key: &str, want_text: &mut bool, want_map: &mut bool) {
    match key_kind(key) {
        KeyKind::Unknown => {}
        KeyKind::Dependencies | KeyKind::OptionalDependencies => {
            *want_text = true;
            *want_map = true;
        }
        _ => *want_text = true,
    }
}

enum Head<'a> {
    Skip,
    Colon(Keys<'a>),
    Legacy {
        key: Cow<'a, str>,
        value: ValueExpr<'a>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Name,
    Version,
    Uid,
    Resolved,
    Integrity,
    Registry,
    Dependencies,
    OptionalDependencies,
    Unknown,
}

impl KeyKind {
    fn index(self) -> Option<usize> {
        match self {
            KeyKind::Name => Some(0),
            KeyKind::Version => Some(1),
            KeyKind::Uid => Some(2),
            KeyKind::Resolved => Some(3),
            KeyKind::Integrity => Some(4),
            KeyKind::Registry => Some(5),
            KeyKind::Dependencies => Some(6),
            KeyKind::OptionalDependencies => Some(7),
            KeyKind::Unknown => None,
        }
    }
}

fn key_kind(key: &str) -> KeyKind {
    match key {
        "name" => KeyKind::Name,
        "version" => KeyKind::Version,
        "uid" => KeyKind::Uid,
        "resolved" => KeyKind::Resolved,
        "integrity" => KeyKind::Integrity,
        "registry" => KeyKind::Registry,
        "dependencies" => KeyKind::Dependencies,
        "optionalDependencies" => KeyKind::OptionalDependencies,
        _ => KeyKind::Unknown,
    }
}

struct CostObject {
    total: usize,
    entries: Map<String, usize>,
}

impl CostObject {
    fn new() -> Self {
        Self {
            total: VALUE_COST,
            entries: Map::new(),
        }
    }

    fn set(&mut self, key: String, cost: usize) {
        let key_len = key.len();
        if let Some(old) = self.entries.insert(key, cost) {
            self.total = self.total - old + cost;
        } else {
            self.total += key_len + cost;
        }
    }
}

struct EntryCost {
    total: usize,
    known: [Option<usize>; 8],
    unknown: Option<Map<String, usize>>,
}

impl EntryCost {
    fn new() -> Self {
        Self {
            total: VALUE_COST,
            known: [None; 8],
            unknown: None,
        }
    }

    fn set(&mut self, key: &str, kind: KeyKind, cost: usize) {
        if let Some(index) = kind.index() {
            if let Some(old) = self.known[index].replace(cost) {
                self.total = self.total - old + cost;
            } else {
                self.total += key.len() + cost;
            }
            return;
        }
        let unknown = self.unknown.get_or_insert_with(Map::new);
        if let Some(old) = unknown.insert(key.to_owned(), cost) {
            self.total = self.total - old + cost;
        } else {
            self.total += key.len() + cost;
        }
    }
}

struct TopExpression<'a> {
    cost: usize,
    len: usize,
    raw: Option<RawEntry>,
    scalar: Option<Literal<'a>>,
}

impl<'a> TopExpression<'a> {
    fn object(raw: RawEntry, cost: usize) -> Self {
        Self {
            cost,
            len: 0,
            raw: Some(raw),
            scalar: None,
        }
    }

    fn scalar(lit: Literal<'a>) -> Self {
        Self {
            cost: lit.cost,
            len: 0,
            raw: None,
            scalar: Some(lit),
        }
    }

    fn array(cost: usize, len: usize) -> Self {
        Self {
            cost,
            len,
            raw: None,
            scalar: None,
        }
    }
}

fn insert_top<'a>(
    entries: &mut Map<String, Entry>,
    errors: &mut Map<String, (usize, String)>,
    keys: Keys<'a>,
    result: Result<Entry, String>,
    sequence: usize,
) {
    match result {
        Ok(entry) => match keys {
            Keys::One(key) => {
                errors.remove(key.as_ref());
                entries.insert(key.into_owned(), entry);
            }
            Keys::Many(mut keys) => {
                if let Some(last) = keys.pop() {
                    for key in keys {
                        errors.remove(key.as_ref());
                        entries.insert(key.into_owned(), entry.clone());
                    }
                    errors.remove(last.as_ref());
                    entries.insert(last.into_owned(), entry);
                }
            }
        },
        Err(message) => {
            for key in keys.into_iter() {
                entries.remove(key.as_ref());
                errors.insert(key.into_owned(), (sequence, message.clone()));
            }
        }
    }
}

struct RawEntry {
    name: Option<String>,
    version: Option<String>,
    uid: Option<String>,
    resolved: Option<String>,
    integrity: Option<String>,
    registry: Option<String>,
    dependencies: Option<Map<String, String>>,
    optional_dependencies: Option<Map<String, String>>,
    invalid: [Option<String>; 8],
}

impl Default for RawEntry {
    fn default() -> Self {
        Self {
            name: None,
            version: None,
            uid: None,
            resolved: None,
            integrity: None,
            registry: None,
            dependencies: None,
            optional_dependencies: None,
            invalid: std::array::from_fn(|_| None),
        }
    }
}

fn apply_entry_keys<'a>(
    raw: &mut RawEntry,
    costs: &mut EntryCost,
    keys: Keys<'a>,
    value: ValueExpr<'a>,
) {
    match keys {
        Keys::One(key) => apply_entry_key(raw, costs, &key, value),
        Keys::Many(mut keys) => {
            if let Some(last) = keys.pop() {
                for key in keys {
                    apply_entry_key(raw, costs, &key, value.clone());
                }
                apply_entry_key(raw, costs, &last, value);
            }
        }
    }
}

fn apply_entry_key<'a>(raw: &mut RawEntry, costs: &mut EntryCost, key: &str, value: ValueExpr<'a>) {
    let kind = key_kind(key);
    let value_cost = value.cost();
    costs.set(key, kind, value_cost);
    match kind {
        KeyKind::Unknown => {}
        KeyKind::Name => set_option_scalar(&mut raw.name, &mut raw.invalid[0], value),
        KeyKind::Version => set_required_scalar(&mut raw.version, &mut raw.invalid[1], value),
        KeyKind::Uid => set_option_scalar(&mut raw.uid, &mut raw.invalid[2], value),
        KeyKind::Resolved => set_option_scalar(&mut raw.resolved, &mut raw.invalid[3], value),
        KeyKind::Integrity => set_option_scalar(&mut raw.integrity, &mut raw.invalid[4], value),
        KeyKind::Registry => set_option_scalar(&mut raw.registry, &mut raw.invalid[5], value),
        KeyKind::Dependencies => set_option_map(&mut raw.dependencies, &mut raw.invalid[6], value),
        KeyKind::OptionalDependencies => {
            set_option_map(&mut raw.optional_dependencies, &mut raw.invalid[7], value)
        }
    }
}

fn scalar_unexpected(kind: ScalarKind, text: Option<&str>) -> String {
    match kind {
        ScalarKind::Null => String::from("null"),
        ScalarKind::Bool(b) => format!("boolean `{b}`"),
        ScalarKind::Str => match text {
            Some(value) => format!("string {value:?}"),
            None => String::from("string"),
        },
    }
}

fn set_option_scalar(
    field: &mut Option<String>,
    invalid: &mut Option<String>,
    value: ValueExpr<'_>,
) {
    match value {
        ValueExpr::Scalar { kind, text, .. } => match kind {
            ScalarKind::Null => {
                *field = None;
                *invalid = None;
            }
            ScalarKind::Str => {
                *field = text.map(Cow::into_owned);
                *invalid = None;
            }
            ScalarKind::Bool(b) => {
                *field = None;
                *invalid = Some(format!("invalid type: boolean `{b}`, expected a string"));
            }
        },
        ValueExpr::Map { .. } => {
            *field = None;
            *invalid = Some(String::from("invalid type: map, expected a string"));
        }
        ValueExpr::Array { .. } => {
            *field = None;
            *invalid = Some(String::from("invalid type: sequence, expected a string"));
        }
    }
}

fn set_required_scalar(
    field: &mut Option<String>,
    invalid: &mut Option<String>,
    value: ValueExpr<'_>,
) {
    match value {
        ValueExpr::Scalar { kind, text, .. } => match kind {
            ScalarKind::Str => {
                *field = text.map(Cow::into_owned);
                *invalid = None;
            }
            other => {
                *field = None;
                *invalid = Some(format!(
                    "invalid type: {}, expected a string",
                    scalar_unexpected(other, None)
                ));
            }
        },
        ValueExpr::Map { .. } => {
            *field = None;
            *invalid = Some(String::from("invalid type: map, expected a string"));
        }
        ValueExpr::Array { .. } => {
            *field = None;
            *invalid = Some(String::from("invalid type: sequence, expected a string"));
        }
    }
}

fn set_option_map(
    field: &mut Option<Map<String, String>>,
    invalid: &mut Option<String>,
    value: ValueExpr<'_>,
) {
    match value {
        ValueExpr::Scalar { kind, text, .. } => match kind {
            ScalarKind::Null => {
                *field = None;
                *invalid = None;
            }
            other => {
                *field = None;
                let expected = scalar_unexpected(other, text.as_deref());
                *invalid = Some(format!("invalid type: {expected}, expected a map"));
            }
        },
        ValueExpr::Map {
            parsed: Some(parsed),
            ..
        } => {
            if let Some(other) = parsed.other.as_ref()
                && let Some((value, _)) = other.values().next()
            {
                *field = None;
                *invalid = Some(format!(
                    "invalid type: {}, expected a string",
                    value.unexpected()
                ));
            } else {
                *field = Some(parsed.strings);
                *invalid = None;
            }
        }
        ValueExpr::Map { parsed: None, .. } => {
            *field = None;
            *invalid = Some(String::from("invalid type: map, expected a map"));
        }
        ValueExpr::Array { .. } => {
            *field = None;
            *invalid = Some(String::from("invalid type: sequence, expected a map"));
        }
    }
}

fn validate_entry(raw: RawEntry) -> Result<Entry, String> {
    if let Some(message) = raw.invalid.iter().flatten().next() {
        return Err(message.clone());
    }
    let Some(version) = raw.version else {
        return Err(String::from("missing field `version`"));
    };
    Ok(Entry {
        name: raw.name,
        version,
        uid: raw.uid,
        resolved: raw.resolved,
        integrity: raw.integrity,
        registry: raw.registry,
        dependencies: raw.dependencies,
        optional_dependencies: raw.optional_dependencies,
    })
}

#[cfg(test)]
mod tests {
    use std::{path::Path, str::FromStr};

    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use super::*;
    use crate::{Lockfile, Yarn1Lockfile};

    fn version_entry(version: &str) -> Entry {
        Entry {
            version: version.to_owned(),
            ..Default::default()
        }
    }

    fn parse_lockfile(input: &str) -> Result<Yarn1Lockfile, crate::Error> {
        Yarn1Lockfile::from_str(input)
    }

    #[test]
    fn parses_basic_lockfile_with_multikey_and_optional_dependencies() {
        let input = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1


"@babel/code-frame@^7.0.0", "@babel/code-frame@^7.10.4":
  version "7.24.2"
  resolved "https://registry.yarnpkg.com/@babel/code-frame/-/code-frame-7.24.2.tgz#718b"
  integrity sha512-y5+
  dependencies:
    "@babel/highlight" "^7.24.2"
    picocolors "^1.0.0"

lodash@^4.17.21:
  version "4.17.21"
  resolved "https://registry.yarnpkg.com/lodash/-/lodash-4.17.21.tgz"
  integrity sha512-v2k
  registry npm

fsevents@^2.3.2:
  version "2.3.3"
  resolved "https://registry.yarnpkg.com/fsevents/-/fsevents-2.3.3.tgz"
  integrity sha512-abc
  optionalDependencies:
    node-gyp "^9.0.0"
"#;
        let lockfile = parse_lockfile(input).unwrap();
        let mut babel = version_entry("7.24.2");
        babel.resolved = Some(
            "https://registry.yarnpkg.com/@babel/code-frame/-/code-frame-7.24.2.tgz#718b".into(),
        );
        babel.integrity = Some("sha512-y5+".into());
        babel.dependencies = Some(
            [
                ("@babel/highlight".to_string(), "^7.24.2".to_string()),
                ("picocolors".to_string(), "^1.0.0".to_string()),
            ]
            .into_iter()
            .collect(),
        );
        let mut lodash = version_entry("4.17.21");
        lodash.resolved = Some("https://registry.yarnpkg.com/lodash/-/lodash-4.17.21.tgz".into());
        lodash.integrity = Some("sha512-v2k".into());
        lodash.registry = Some("npm".into());
        let mut fsevents = version_entry("2.3.3");
        fsevents.resolved =
            Some("https://registry.yarnpkg.com/fsevents/-/fsevents-2.3.3.tgz".into());
        fsevents.integrity = Some("sha512-abc".into());
        fsevents.optional_dependencies = Some(
            [("node-gyp".to_string(), "^9.0.0".to_string())]
                .into_iter()
                .collect(),
        );
        let expected: Map<String, Entry> = [
            ("@babel/code-frame@^7.0.0".to_string(), babel.clone()),
            ("@babel/code-frame@^7.10.4".to_string(), babel),
            ("lodash@^4.17.21".to_string(), lodash),
            ("fsevents@^2.3.2".to_string(), fsevents),
        ]
        .into_iter()
        .collect();
        assert_eq!(lockfile.inner, expected);
        let encoded = lockfile.encode().unwrap();
        let reparsed = Yarn1Lockfile::from_bytes(&encoded).unwrap();
        assert_eq!(reparsed.inner, expected);
    }

    #[test]
    fn parses_crlf_fixture_and_matches_lf() {
        let crlf = include_bytes!("../../tests/fixtures/yarn1-crlf.lock");
        assert!(crlf.windows(2).any(|window| window == b"\r\n"));
        let lf: Vec<u8> = {
            let mut out = Vec::with_capacity(crlf.len());
            let mut i = 0;
            while i < crlf.len() {
                if crlf[i] == b'\r' && crlf.get(i + 1) == Some(&b'\n') {
                    out.push(b'\n');
                    i += 2;
                } else {
                    out.push(crlf[i]);
                    i += 1;
                }
            }
            out
        };
        let from_crlf = Yarn1Lockfile::from_bytes(crlf).unwrap();
        let from_lf = Yarn1Lockfile::from_bytes(&lf).unwrap();
        assert_eq!(from_crlf.inner, from_lf.inner);
        let mut pkg = version_entry("1.2.3");
        pkg.resolved = Some("https://registry.yarnpkg.com/@scope/pkg/-/pkg-1.2.3.tgz#abc".into());
        pkg.integrity = Some("sha512-crlf==".into());
        pkg.dependencies = Some(
            [
                ("dep".to_string(), "2.0.0".to_string()),
                ("@scope/other".to_string(), "^1.0.0".to_string()),
            ]
            .into_iter()
            .collect(),
        );
        let mut dep = version_entry("2.0.0");
        dep.resolved = Some("https://registry.yarnpkg.com/dep/-/dep-2.0.0.tgz#def".into());
        dep.integrity = Some("sha512-crlf2==".into());
        dep.optional_dependencies = Some(
            [("opt".to_string(), "^3.0.0".to_string())]
                .into_iter()
                .collect(),
        );
        let other = version_entry("1.0.0");
        let expected: Map<String, Entry> = [
            ("@scope/pkg@^1.0.0".to_string(), pkg.clone()),
            ("@scope/pkg@~1.2.0".to_string(), pkg),
            ("dep@2.0.0".to_string(), dep),
            ("@scope/other@^1.0.0".to_string(), other),
        ]
        .into_iter()
        .collect();
        assert_eq!(from_crlf.inner, expected);
        let encoded = String::from_utf8(from_crlf.encode().unwrap()).unwrap();
        assert!(!encoded.contains('\r'));
        assert_eq!(Yarn1Lockfile::from_str(&encoded).unwrap().inner, expected);
        let pruned = from_crlf.subgraph(&[], &["dep@2.0.0".to_string()]).unwrap();
        let encoded = String::from_utf8(pruned.encode().unwrap()).unwrap();
        assert!(encoded.contains("dep@2.0.0"));
        assert!(!encoded.contains("@scope/pkg@^1.0.0"));
        let reparsed = Yarn1Lockfile::from_bytes(encoded.as_bytes()).unwrap();
        assert!(reparsed.inner.contains_key("dep@2.0.0"));
        assert!(!reparsed.inner.contains_key("@scope/pkg@^1.0.0"));
    }

    #[test]
    fn parses_repository_yarn_classic_examples() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let docker = std::fs::read(root.join("examples/with-docker/yarn.lock")).unwrap();
        let lockfile = Yarn1Lockfile::from_bytes(&docker).unwrap();
        assert!(lockfile.inner.len() >= 700);
        let entry = lockfile.inner.get("@babel/code-frame@^7.0.0").unwrap();
        assert_eq!(entry.version, "7.23.5");
        assert_eq!(
            entry.resolved.as_deref(),
            Some(
                "https://registry.yarnpkg.com/@babel/code-frame/-/code-frame-7.23.5.tgz#9009b69a8c602293476ad598ff53e4562e15c244"
            )
        );
        assert_eq!(
            entry.integrity.as_deref(),
            Some(
                "sha512-CgH3s1a96LipHCmSUmYFPwY7MNx8C3avkq7i4Wl3cfa662ldtUe4VM1TPXX70pfmrlWTb6jLqTYrZyT2ZTJBgA=="
            )
        );
        let deps = entry.dependencies.as_ref().unwrap();
        assert_eq!(
            deps.get("@babel/highlight").map(String::as_str),
            Some("^7.23.4")
        );
        assert_eq!(deps.get("chalk").map(String::as_str), Some("^2.4.2"));
        assert_eq!(lockfile.inner.get("@babel/code-frame@^7.23.5"), Some(entry));
        let resolved = lockfile
            .resolve_package("", "@babel/code-frame", "^7.0.0")
            .unwrap()
            .unwrap();
        assert_eq!(resolved.version, "7.23.5");
        assert_eq!(
            lockfile
                .all_dependencies(&resolved.key)
                .unwrap()
                .unwrap()
                .get("chalk"),
            Some(&"^2.4.2".to_string())
        );
        let encoded = lockfile.encode().unwrap();
        let reparsed = Yarn1Lockfile::from_bytes(&encoded).unwrap();
        assert_eq!(reparsed.inner, lockfile.inner);

        let rnw = std::fs::read(root.join("examples/with-react-native-web/yarn.lock")).unwrap();
        let lockfile = Yarn1Lockfile::from_bytes(&rnw).unwrap();
        assert!(lockfile.inner.len() >= 800);
        let entry = lockfile.inner.get("@babel/code-frame@^7.20.0").unwrap();
        assert_eq!(entry.version, "7.29.0");
        assert_eq!(
            entry
                .dependencies
                .as_ref()
                .unwrap()
                .get("js-tokens")
                .map(String::as_str),
            Some("^4.0.0")
        );
        assert_eq!(lockfile.inner.get("@babel/code-frame@^7.28.6"), Some(entry));
        assert_eq!(lockfile.inner.get("@babel/code-frame@^7.29.0"), Some(entry));
        let encoded = lockfile.encode().unwrap();
        let reparsed = Yarn1Lockfile::from_bytes(&encoded).unwrap();
        assert_eq!(reparsed.inner, lockfile.inner);
    }

    #[test]
    fn handles_spaces_tabs_quoting_escapes_and_multiline_strings() {
        let input = "# tab\tcomment\n\n  \n\"weird\\\"key\\\\name@^1\":\n  version\t:\t\"1.0.0\"\n  resolved \"https://x.com/a\\nb\"\n  name\t\"a\\/b\\tc\\rd\\\"e\\\\f\"\n  uid\t\tabc\n  registry: npm\n\nmultiline@^1:\n  version \"a\nb\"\n";
        let lockfile = parse_lockfile(input).unwrap();
        let mut expected = version_entry("1.0.0");
        expected.resolved = Some("https://x.com/a\nb".into());
        expected.name = Some("a/b\tc\rd\"e\\f".into());
        expected.uid = Some("abc".into());
        expected.registry = Some("npm".into());
        let multiline = version_entry("a\nb");
        assert_eq!(
            lockfile.inner,
            [
                ("weird\"key\\name@^1".to_string(), expected),
                ("multiline@^1".to_string(), multiline),
            ]
            .into_iter()
            .collect::<Map<_, _>>()
        );
    }

    #[test]
    fn handles_multikey_duplicates_and_unknown_fields() {
        let input = r#"a@^1, b@^2, c@^3:
  version "1.0.0"
  languageName node
  extra:
    nested "x"
    a, b: value
  os:
    - linux
    - darwin
  dependencies:
    dep "^1.0.0"
    dep "2.0.0"
    other "3.0.0"

a@^1:
  version "2.0.0"

dup@1:
  version: null
  version: "1.0.0"
  dependencies:
    a: true
    a: "1.0.0"

"field-multikey@1":
  version, version: "1.0.0"
  name, uid: "same"

"@scope/quoted@^1":
  version: "1.0.0"

_extra@1:
  version "1.0.0"

--flag@1, other@1:
  version "1.0.0"
"#;
        let lockfile = parse_lockfile(input).unwrap();
        let mut abc = version_entry("1.0.0");
        abc.dependencies = Some(
            [
                ("dep".to_string(), "2.0.0".to_string()),
                ("other".to_string(), "3.0.0".to_string()),
            ]
            .into_iter()
            .collect(),
        );
        let mut dup = version_entry("1.0.0");
        dup.dependencies = Some(
            [("a".to_string(), "1.0.0".to_string())]
                .into_iter()
                .collect(),
        );
        let mut field_multi = version_entry("1.0.0");
        field_multi.name = Some("same".into());
        field_multi.uid = Some("same".into());
        let expected: Map<String, Entry> = [
            ("a@^1".to_string(), version_entry("2.0.0")),
            ("b@^2".to_string(), abc.clone()),
            ("c@^3".to_string(), abc),
            ("dup@1".to_string(), dup),
            ("field-multikey@1".to_string(), field_multi),
            ("@scope/quoted@^1".to_string(), version_entry("1.0.0")),
            ("_extra@1".to_string(), version_entry("1.0.0")),
            ("--flag@1".to_string(), version_entry("1.0.0")),
            ("other@1".to_string(), version_entry("1.0.0")),
        ]
        .into_iter()
        .collect();
        assert_eq!(lockfile.inner, expected);

        let empty = parse_lockfile("").unwrap();
        assert!(empty.inner.is_empty());
        let comments = parse_lockfile("# just a comment\n\n   \n# another\n").unwrap();
        assert!(comments.inner.is_empty());
        let eof_comment = parse_lockfile("# just a comment").unwrap();
        assert!(eof_comment.inner.is_empty());
        let trailing_newline_missing = parse_lockfile(
            "foo@^1:
  version \"1.0.0\"",
        )
        .unwrap();
        assert_eq!(
            trailing_newline_missing
                .inner
                .get("foo@^1")
                .unwrap()
                .version,
            "1.0.0"
        );
    }

    #[test]
    fn handles_unknown_nested_arrays_and_scalar_coercion() {
        let input = r#"foo@^1:
  version "1.0.0"
  extra: true
  extraNull: null
  nested:
    a: true
    b: false
    c: null
    d: 123
    e: "text"
    f, g: value
    array:
      - one
      - two
      - null
      - true
      - 123
      - 
        key: value

legacy@^1:
  version true
  resolved false
  uid null
  name null
  registry "npm"
"#;
        let lockfile = parse_lockfile(input).unwrap();
        let foo = version_entry("1.0.0");
        let mut legacy = version_entry("true");
        legacy.resolved = Some("false".into());
        legacy.registry = Some("npm".into());
        assert_eq!(
            lockfile.inner,
            [
                ("foo@^1".to_string(), foo),
                ("legacy@^1".to_string(), legacy),
            ]
            .into_iter()
            .collect::<Map<_, _>>()
        );
    }

    fn error_message(input: &str) -> String {
        parse_lockfile(input).unwrap_err().to_string()
    }

    #[test]
    fn rejects_invalid_entries_and_reports_diagnostics() {
        assert_eq!(
            error_message("foo@^1:\n  version: null\n"),
            "Unable to convert from json: invalid type: null, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  version: true\n"),
            "Unable to convert from json: invalid type: boolean `true`, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  version: false\n"),
            "Unable to convert from json: invalid type: boolean `false`, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  version null\n"),
            "Unable to convert from json: invalid type: null, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  resolved \"https://x\"\n"),
            "Unable to convert from json: missing field `version`"
        );
        assert_eq!(
            error_message("foo@^1:\n"),
            "Unable to convert from json: missing field `version`"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  name: true\n"),
            "Unable to convert from json: invalid type: boolean `true`, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  dependencies: true\n"),
            "Unable to convert from json: invalid type: boolean `true`, expected a map"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  dependencies: \"abc\"\n"),
            "Unable to convert from json: invalid type: string \"abc\", expected a map"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  dependencies:\n    - a\n"),
            "Unable to convert from json: invalid type: sequence, expected a map"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  dependencies:\n    a: true\n"),
            "Unable to convert from json: invalid type: boolean `true`, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  dependencies:\n    a: null\n"),
            "Unable to convert from json: invalid type: null, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  dependencies:\n    a:\n      - x\n"),
            "Unable to convert from json: invalid type: sequence, expected a string"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\n  dependencies:\n    a:\n      b: c\n"),
            "Unable to convert from json: invalid type: map, expected a string"
        );
        assert_eq!(
            error_message("foo@^1: bar\n"),
            "Unable to convert from json: invalid type: string \"bar\", expected struct Entry"
        );
        assert_eq!(
            error_message("foo@^1: null\n"),
            "Unable to convert from json: invalid type: null, expected struct Entry"
        );
        assert_eq!(
            error_message("foo@^1: true\n"),
            "Unable to convert from json: invalid type: boolean `true`, expected struct Entry"
        );
        assert_eq!(
            error_message("foo@^1:\n  - x\n"),
            "Unable to convert from json: invalid length 1, expected struct Entry with 8 elements"
        );
        assert_eq!(
            error_message("foo@^1:\n  version \"1.0.0\"\nfoo@^1:\n  version: null\n"),
            "Unable to convert from json: invalid type: null, expected a string"
        );
        assert_eq!(
            parse_lockfile("foo@^1:\n  version: null\nfoo@^1:\n  version: \"1.0.0\"\n")
                .unwrap()
                .inner
                .get("foo@^1")
                .unwrap()
                .version,
            "1.0.0"
        );
        for malformed in [
            "foo@^1:\n  version: nullfoo\n",
            "foo@^1:\n  version nullfoo\n",
            "foo@^1:\n  version \"1.0.0\" \n",
            "foo@^1:\n  version \"a\\qb\"\n",
            "_a@1, b@1:\n  version \"1.0.0\"\n",
            "a@1, .b@1:\n  version \"1.0.0\"\n",
            "foo@^1:\n  version \"1.0.0\"\n  extra: 'abc'\n",
            "foo@^1:\n  version \"1.0.0\"\n  extra: [a]\n",
            "foo@^1:\n  version \"1.0.0\"\n  extra:\n    - linux",
        ] {
            let error = error_message(malformed);
            assert!(
                error.starts_with("Unable to parse: "),
                "{malformed:?} -> {error}"
            );
        }
    }

    #[test]
    fn preserves_expansion_and_depth_budgets() {
        let wide = |keys: usize, dependencies: usize| {
            let keys: Vec<String> = (0..keys).map(|key| format!("pkg{key}@^1.0.0")).collect();
            let mut lockfile = format!(
                "{}:\n  version \"1.0.0\"\n  dependencies:\n",
                keys.join(", ")
            );
            for dependency in 0..dependencies {
                lockfile.push_str(&format!("    dep{dependency} \"2.0.0\"\n"));
            }
            lockfile
        };
        assert_eq!(parse(&wide(10, 10)).unwrap().len(), 10);
        assert!(parse(&wide(2_000, 2_000)).is_err());
        assert!(matches!(
            parse(&wide(2_000, 2_000)).unwrap_err(),
            Error::Expands { .. }
        ));

        let wide_unknown = |keys: usize, block: usize| {
            let keys: Vec<String> = (0..keys).map(|key| format!("pkg{key}@^1.0.0")).collect();
            let mut lockfile = format!(
                "{}:\n  version \"1.0.0\"\n  peerDependencies:\n",
                keys.join(", ")
            );
            for dependency in 0..block {
                lockfile.push_str(&format!("    dep{dependency} \"2.0.0\"\n"));
            }
            lockfile
        };
        assert!(parse(&wide_unknown(5, 5)).is_ok());
        assert!(matches!(
            parse(&wide_unknown(1_000, 2_000)).unwrap_err(),
            Error::Expands { .. }
        ));

        let mut nested = String::new();
        for level in 0..=40 {
            nested.push_str(&" ".repeat(level * 2));
            nested.push_str(&format!("k{level}a, k{level}b:\n"));
        }
        nested.push_str(&format!("{}name: foo\n", " ".repeat(41 * 2)));
        assert!(matches!(parse(&nested).unwrap_err(), Error::Expands { .. }));

        let keys: Vec<String> = (0..1_000).map(|key| format!("k{key}")).collect();
        let long = format!("{}:\n  name: {}\n", keys.join(", "), "x".repeat(1 << 17));
        assert!(matches!(parse(&long).unwrap_err(), Error::Expands { .. }));

        let mut deep = String::new();
        for level in 0..=64 {
            deep.push_str(&" ".repeat(level * 2));
            deep.push_str(&format!("k{level}:\n"));
        }
        deep.push_str(&format!("{}name: foo\n", " ".repeat(65 * 2)));
        assert!(matches!(parse(&deep).unwrap_err(), Error::Nests { .. }));

        let mut deep800 = String::new();
        for level in 0..800 {
            deep800.push_str(&" ".repeat(level * 2));
            deep800.push_str(&format!("k{level}:\n"));
        }
        assert!(matches!(parse(&deep800).unwrap_err(), Error::Nests { .. }));
    }

    #[test]
    fn rejects_non_utf8_input() {
        let error = Yarn1Lockfile::from_bytes(&[0xff, 0xfe]).unwrap_err();
        assert!(error.to_string().contains("non-utf8"));
    }

    #[test]
    fn validates_generated_structures_through_field_rules() {
        let input =
            "a@1:\n  version \"1\"\n  meta:\n    technically a name: foo\n    nested:\n      k: \
             v\n";
        assert!(parse(input).is_ok());
    }

    #[derive(Clone, Debug)]
    struct GeneratedEntry {
        index: usize,
        variant: u8,
        multikey: bool,
        quoted_key: bool,
        colon_style: bool,
        resolved: bool,
        integrity: bool,
        uid: bool,
        registry: bool,
        dependencies: Vec<(usize, u8)>,
        optional_dependencies: Vec<(usize, u8)>,
        unknown_scalar: bool,
        unknown_nested: bool,
    }

    impl GeneratedEntry {
        fn name(&self) -> String {
            format!("pkg-{}", self.index)
        }

        fn version(&self) -> String {
            format!("1.{}.{}", self.variant, self.index)
        }

        fn keys(&self) -> Vec<(String, String)> {
            let mut keys = vec![(self.name(), format!("^{}.0.0", self.variant))];
            if self.multikey {
                keys.push((format!("{}-alt", self.name()), "^2.0.0".to_string()));
            }
            keys
        }

        fn deps(&self) -> Map<String, String> {
            self.dependencies
                .iter()
                .enumerate()
                .map(|(i, (_, range))| (format!("dep-{}-{i}", self.index), format!("{range}.0.0")))
                .collect()
        }

        fn opt_deps(&self) -> Map<String, String> {
            self.optional_dependencies
                .iter()
                .enumerate()
                .map(|(i, (_, range))| (format!("opt-{}-{i}", self.index), format!("{range}.0.0")))
                .collect()
        }

        fn expected(&self) -> Entry {
            let mut entry = version_entry(&self.version());
            if self.resolved {
                entry.resolved = Some(format!(
                    "https://registry.example/pkg-{}.tgz#hash{}",
                    self.index, self.index
                ));
            }
            if self.integrity {
                entry.integrity = Some(format!("sha512-abc{}", self.index));
            }
            if self.uid {
                entry.uid = Some(format!("uid{}", self.index));
            }
            if self.registry {
                entry.registry = Some(String::from("npm"));
            }
            if !self.dependencies.is_empty() {
                entry.dependencies = Some(self.deps());
            }
            if !self.optional_dependencies.is_empty() {
                entry.optional_dependencies = Some(self.opt_deps());
            }
            entry
        }

        fn render(&self) -> String {
            let mut out = String::new();
            let keys = self.keys();
            let key_line = keys
                .iter()
                .map(|(name, range)| format!("{name}@{range}"))
                .map(|key| {
                    if self.quoted_key || key.contains(':') {
                        format!("\"{key}\"")
                    } else {
                        key
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&key_line);
            out.push_str(":\n");
            let scalar = |out: &mut String, name: &str, value: &str| {
                if self.colon_style {
                    out.push_str(&format!("  {name}: {value}\n"));
                } else {
                    out.push_str(&format!("  {name} {value}\n"));
                }
            };
            scalar(&mut out, "version", &format!("\"{}\"", self.version()));
            if self.resolved {
                scalar(
                    &mut out,
                    "resolved",
                    &format!(
                        "\"https://registry.example/pkg-{}.tgz#hash{}\"",
                        self.index, self.index
                    ),
                );
            }
            if self.integrity {
                scalar(&mut out, "integrity", &format!("sha512-abc{}", self.index));
            }
            if self.uid {
                scalar(&mut out, "uid", &format!("uid{}", self.index));
            }
            if self.registry {
                scalar(&mut out, "registry", "npm");
            }
            if !self.dependencies.is_empty() {
                out.push_str("  dependencies:\n");
                for (name, range) in self.deps() {
                    out.push_str(&format!("    {name} \"{range}\"\n"));
                }
            }
            if !self.optional_dependencies.is_empty() {
                out.push_str("  optionalDependencies:\n");
                for (name, range) in self.opt_deps() {
                    out.push_str(&format!("    {name} \"{range}\"\n"));
                }
            }
            if self.unknown_scalar {
                scalar(&mut out, "languageName", "node");
            }
            if self.unknown_nested {
                out.push_str("  extra:\n    nested \"x\"\n");
            }
            out.push('\n');
            out
        }
    }

    #[derive(Clone, Debug)]
    struct GeneratedCase {
        crlf: bool,
        entries: Vec<GeneratedEntry>,
    }

    impl GeneratedCase {
        fn render(&self) -> String {
            let mut out = String::from(
                "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.\n# yarn \
                 lockfile v1\n\n\n",
            );
            for entry in &self.entries {
                out.push_str(&entry.render());
            }
            if self.crlf {
                out = out.replace('\n', "\r\n");
            }
            out
        }

        fn expected(&self) -> Map<String, Entry> {
            let mut expected = Map::new();
            for entry in &self.entries {
                let value = entry.expected();
                for (name, range) in entry.keys() {
                    expected.insert(format!("{name}@{range}"), value.clone());
                }
            }
            expected
        }
    }

    fn generated_entry(index: usize) -> impl Strategy<Value = GeneratedEntry> {
        (
            0u8..4,
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            prop::collection::vec((0usize..3, 1u8..3), 0..3),
            prop::collection::vec((0usize..3, 1u8..3), 0..3),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(
                move |(
                    variant,
                    multikey,
                    quoted_key,
                    colon_style,
                    resolved,
                    integrity,
                    uid,
                    registry,
                    dependencies,
                    optional_dependencies,
                    unknown_scalar,
                    unknown_nested,
                )| GeneratedEntry {
                    index,
                    variant,
                    multikey,
                    quoted_key,
                    colon_style,
                    resolved,
                    integrity,
                    uid,
                    registry,
                    dependencies,
                    optional_dependencies,
                    unknown_scalar,
                    unknown_nested,
                },
            )
    }

    fn generated_case() -> impl Strategy<Value = GeneratedCase> {
        (
            any::<bool>(),
            prop::collection::vec(generated_entry(0), 0..3)
                .prop_flat_map(|entries| {
                    let len = entries.len();
                    (Just(entries), prop::collection::vec(0usize..4, len))
                })
                .prop_map(|(entries, variants)| {
                    entries
                        .into_iter()
                        .enumerate()
                        .map(|(index, mut entry)| {
                            entry.index = index;
                            if let Some(variant) = variants.get(index) {
                                entry.variant = *variant as u8;
                            }
                            entry
                        })
                        .collect::<Vec<_>>()
                }),
        )
            .prop_map(|(crlf, entries)| GeneratedCase { crlf, entries })
            .prop_filter("at least one entry", |case| !case.entries.is_empty())
    }

    proptest! {
        #[test]
        fn generated_valid_lockfiles_match_expected_semantics(case in generated_case()) {
            let input = case.render();
            let lockfile = Yarn1Lockfile::from_str(&input)
                .map_err(|error| TestCaseError::fail(format!("{error}\n{input}")))?;
            let expected = case.expected();
            prop_assert_eq!(&lockfile.inner, &expected);
            let encoded = lockfile
                .encode()
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
            let encoded = std::str::from_utf8(&encoded)
                .map_err(|error| TestCaseError::fail(error.to_string()))?;
            let reparsed = Yarn1Lockfile::from_str(encoded)
                .map_err(|error| TestCaseError::fail(format!("{error}\n{encoded}")))?;
            prop_assert_eq!(&reparsed.inner, &expected);
        }

        #[test]
        fn generated_malformed_entries_report_expected_errors(
            colon in any::<bool>(),
            kind in 0u8..6,
            quoted in any::<bool>(),
        ) {
            let key = if quoted { "\"bad@pkg@^1\"" } else { "bad@pkg@^1" };
            let sep = if colon { ":" } else { "" };
            let input = match kind {
                0 => format!("{key}:\n"),
                1 => format!("{key}:\n  version{sep} null\n"),
                2 if colon => format!("{key}:\n  version: true\n"),
                2 => format!("{key}:\n  version null\n"),
                3 => format!("{key}:\n  version \"1.0.0\"\n  dependencies: true\n"),
                4 => format!("{key}:\n  version \"1.0.0\"\n  dependencies:\n    a: false\n"),
                _ => format!("{key}:\n  version \"1.0.0\"\n  dependencies: \"1.0.0\"\n"),
            };
            let expected = match kind {
                0 => "Unable to convert from json: missing field `version`",
                1 => "Unable to convert from json: invalid type: null, expected a string",
                2 if colon => {
                    "Unable to convert from json: invalid type: boolean `true`, expected a string"
                }
                2 => "Unable to convert from json: invalid type: null, expected a string",
                3 => "Unable to convert from json: invalid type: boolean `true`, expected a map",
                4 => "Unable to convert from json: invalid type: boolean `false`, expected a string",
                _ => "Unable to convert from json: invalid type: string \"1.0.0\", expected a map",
            };
            let error = Yarn1Lockfile::from_str(&input)
                .expect_err("malformed input must fail")
                .to_string();
            prop_assert_eq!(error, expected, "input={:?}", input);
        }
    }
}
