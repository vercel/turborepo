use std::{collections::HashSet, fmt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pos {
    pub line: usize,
    pub column: usize,
}

pub(crate) const MAX_NESTING_DEPTH: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AstValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Enum(String),
    List(Vec<AstValue>),
    Object(Vec<(String, AstValue)>),
    Variable(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Directive {
    pub name: String,
    pub args: Vec<(String, AstValue)>,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub(crate) struct Field {
    pub alias: Option<String>,
    pub name: String,
    pub args: Vec<(String, AstValue)>,
    pub directives: Vec<Directive>,
    pub selection_set: SelectionSet,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub(crate) struct InlineFragment {
    pub type_condition: Option<String>,
    pub directives: Vec<Directive>,
    pub selection_set: SelectionSet,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub(crate) enum Selection {
    Field(Field),
    FragmentSpread {
        name: String,
        directives: Vec<Directive>,
        pos: Pos,
    },
    InlineFragment(InlineFragment),
}

pub(crate) type SelectionSet = Vec<Selection>;

#[derive(Clone, Debug)]
pub(crate) struct TypeRef {
    pub named_type: String,
    pub non_null: bool,
    pub display: String,
}

#[derive(Clone, Debug)]
pub(crate) struct VariableDef {
    pub name: String,
    pub type_ref: TypeRef,
    pub default: Option<AstValue>,
    pub pos: Pos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OperationType {
    Query,
    Mutation,
    Subscription,
}

#[derive(Clone, Debug)]
pub(crate) struct Operation {
    pub operation_type: OperationType,
    pub name: Option<String>,
    pub variable_defs: Vec<VariableDef>,
    pub selection_set: SelectionSet,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub(crate) struct Fragment {
    pub name: String,
    pub type_condition: String,
    pub directives: Vec<Directive>,
    pub selection_set: SelectionSet,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub(crate) struct Document {
    pub operations: Vec<Operation>,
    pub fragments: Vec<Fragment>,
}

#[derive(Debug)]
pub(crate) struct ParseError {
    pub message: String,
    pub pos: Pos,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Parse error at line {}, column {}: {}",
            self.pos.line, self.pos.column, self.message
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Name(String),
    Int(i64),
    Float(f64),
    Str(String),
    Punct(char),
    Spread,
    Eof,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    pos: Pos,
}

struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
    column: usize,
}

impl<'a> Lexer<'a> {
    fn new(src: &'a str) -> Self {
        let mut lexer = Self {
            src,
            pos: 0,
            line: 1,
            column: 1,
        };
        if src.starts_with('\u{feff}') {
            lexer.pos = '\u{feff}'.len_utf8();
            lexer.column += 1;
        }
        lexer
    }

    fn here(&self) -> Pos {
        Pos {
            line: self.line,
            column: self.column,
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.column = 1;
        } else {
            self.column += 1;
        }
        Some(ch)
    }

    fn error<T>(&self, pos: Pos, message: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError {
            message: message.into(),
            pos,
        })
    }

    fn skip_ignored(&mut self) {
        loop {
            match self.peek_char() {
                Some(' ' | '\t' | '\r' | '\n' | ',') => {
                    self.bump();
                }
                Some('#') => {
                    while let Some(c) = self.peek_char() {
                        if c == '\n' || c == '\r' {
                            break;
                        }
                        self.bump();
                    }
                }
                _ => break,
            }
        }
    }

    fn next_token(&mut self) -> Result<Token, ParseError> {
        self.skip_ignored();
        let pos = self.here();
        let Some(ch) = self.peek_char() else {
            return Ok(Token { tok: Tok::Eof, pos });
        };
        match ch {
            '!' | '$' | '&' | '(' | ')' | ':' | '=' | '@' | '[' | ']' | '{' | '|' | '}' => {
                self.bump();
                Ok(Token {
                    tok: Tok::Punct(ch),
                    pos,
                })
            }
            '.' => {
                if self.src[self.pos..].starts_with("...") {
                    self.bump();
                    self.bump();
                    self.bump();
                    Ok(Token {
                        tok: Tok::Spread,
                        pos,
                    })
                } else {
                    self.error(pos, "expected \"...\"")
                }
            }
            '"' => self.lex_string(pos),
            '-' | '0'..='9' => self.lex_number(pos),
            c if c == '_' || c.is_ascii_alphabetic() => {
                let start = self.pos;
                while let Some(c) = self.peek_char() {
                    if c == '_' || c.is_ascii_alphanumeric() {
                        self.bump();
                    } else {
                        break;
                    }
                }
                Ok(Token {
                    tok: Tok::Name(self.src[start..self.pos].to_string()),
                    pos,
                })
            }
            other => self.error(pos, format!("unexpected character {other:?}")),
        }
    }

    fn lex_number(&mut self, pos: Pos) -> Result<Token, ParseError> {
        let start = self.pos;
        if self.peek_char() == Some('-') {
            self.bump();
        }
        let mut is_float = false;
        let mut digits = 0;
        while let Some(c) = self.peek_char() {
            if c.is_ascii_digit() {
                self.bump();
                digits += 1;
            } else {
                break;
            }
        }
        if digits == 0 {
            return self.error(pos, "invalid number");
        }
        if self.peek_char() == Some('.') {
            is_float = true;
            self.bump();
            let mut fraction = 0;
            while let Some(c) = self.peek_char() {
                if c.is_ascii_digit() {
                    self.bump();
                    fraction += 1;
                } else {
                    break;
                }
            }
            if fraction == 0 {
                return self.error(pos, "expected digits after decimal point");
            }
        }
        if matches!(self.peek_char(), Some('e' | 'E')) {
            is_float = true;
            self.bump();
            if matches!(self.peek_char(), Some('+' | '-')) {
                self.bump();
            }
            let mut exponent = 0;
            while let Some(c) = self.peek_char() {
                if c.is_ascii_digit() {
                    self.bump();
                    exponent += 1;
                } else {
                    break;
                }
            }
            if exponent == 0 {
                return self.error(pos, "expected digits in exponent");
            }
        }
        let text = &self.src[start..self.pos];
        if is_float {
            match text.parse::<f64>() {
                Ok(value) => Ok(Token {
                    tok: Tok::Float(value),
                    pos,
                }),
                Err(_) => self.error(pos, "invalid float"),
            }
        } else {
            match text.parse::<i64>() {
                Ok(value) => Ok(Token {
                    tok: Tok::Int(value),
                    pos,
                }),
                Err(_) => self.error(pos, "invalid integer"),
            }
        }
    }

    fn lex_string(&mut self, pos: Pos) -> Result<Token, ParseError> {
        if self.src[self.pos..].starts_with("\"\"\"") {
            self.bump();
            self.bump();
            self.bump();
            let mut out = String::new();
            loop {
                if self.peek_char().is_none() {
                    return self.error(pos, "unterminated block string");
                }
                if self.src[self.pos..].starts_with("\\\"\"\"") {
                    self.bump();
                    self.bump();
                    self.bump();
                    self.bump();
                    out.push_str("\"\"\"");
                    continue;
                }
                if self.src[self.pos..].starts_with("\"\"\"") {
                    self.bump();
                    self.bump();
                    self.bump();
                    break;
                }
                if let Some(c) = self.bump() {
                    out.push(c);
                }
            }
            let out = block_string_value(&out);
            return Ok(Token {
                tok: Tok::Str(out),
                pos,
            });
        }
        self.bump();
        let mut out = String::new();
        loop {
            let Some(c) = self.peek_char() else {
                return self.error(pos, "unterminated string");
            };
            if c == '"' {
                self.bump();
                break;
            }
            if c == '\n' || c == '\r' {
                return self.error(pos, "unterminated string");
            }
            self.bump();
            if c == '\\' {
                let Some(escaped) = self.bump() else {
                    return self.error(pos, "unterminated escape");
                };
                match escaped {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let code = self.hex4(pos)?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.peek_char() == Some('\\') {
                                self.bump();
                                if self.peek_char() == Some('u') {
                                    self.bump();
                                    let low = self.hex4(pos)?;
                                    if (0xDC00..=0xDFFF).contains(&low) {
                                        let combined =
                                            0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                        if let Some(ch) = char::from_u32(combined) {
                                            out.push(ch);
                                            continue;
                                        }
                                    }
                                }
                            }
                            return self.error(pos, "invalid unicode escape");
                        }
                        match char::from_u32(code) {
                            Some(ch) => out.push(ch),
                            None => return self.error(pos, "invalid unicode escape"),
                        }
                    }
                    other => {
                        return self.error(pos, format!("invalid escape character {other:?}"));
                    }
                }
            } else {
                out.push(c);
            }
        }
        Ok(Token {
            tok: Tok::Str(out),
            pos,
        })
    }

    fn hex4(&mut self, pos: Pos) -> Result<u32, ParseError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let Some(c) = self.bump() else {
                return self.error(pos, "incomplete unicode escape");
            };
            let Some(digit) = c.to_digit(16) else {
                return self.error(pos, "invalid unicode escape");
            };
            value = (value << 4) | digit;
        }
        Ok(value)
    }
}

fn block_string_value(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<&str> = normalized.split('\n').collect();
    let mut common_indent: Option<usize> = None;
    for line in lines.iter().skip(1) {
        let indent = line
            .bytes()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        if indent == line.len() {
            continue;
        }
        common_indent = Some(match common_indent {
            Some(current) => current.min(indent),
            None => indent,
        });
    }
    if let Some(indent) = common_indent {
        for line in lines.iter_mut().skip(1) {
            let remove = indent.min(line.len());
            *line = &line[remove..];
        }
    }
    let mut start = 0;
    while start < lines.len() && lines[start].trim().is_empty() {
        start += 1;
    }
    let mut end = lines.len();
    while end > start && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    lines[start..end].join("\n")
}

pub(crate) fn parse(src: &str) -> Result<Document, ParseError> {
    let mut parser = Parser {
        lexer: Lexer::new(src),
        current: Token {
            tok: Tok::Eof,
            pos: Pos { line: 1, column: 1 },
        },
        nesting_depth: 0,
    };
    parser.current = parser.lexer.next_token()?;
    parser.parse_document()
}

struct Parser<'a> {
    lexer: Lexer<'a>,
    current: Token,
    nesting_depth: usize,
}

impl Parser<'_> {
    fn advance(&mut self) -> Result<Token, ParseError> {
        let next = self.lexer.next_token()?;
        Ok(std::mem::replace(&mut self.current, next))
    }

    fn pos(&self) -> Pos {
        self.current.pos
    }

    fn error<T>(&self, message: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError {
            message: message.into(),
            pos: self.current.pos,
        })
    }

    fn is_punct(&self, c: char) -> bool {
        matches!(&self.current.tok, Tok::Punct(p) if *p == c)
    }

    fn with_nesting<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, ParseError>,
    ) -> Result<T, ParseError> {
        if self.nesting_depth >= MAX_NESTING_DEPTH {
            return self.error("query is too deeply nested");
        }
        self.nesting_depth += 1;
        let result = f(self);
        self.nesting_depth -= 1;
        result
    }

    fn eat_punct(&mut self, c: char) -> Result<bool, ParseError> {
        if self.is_punct(c) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn expect_punct(&mut self, c: char) -> Result<Pos, ParseError> {
        if self.is_punct(c) {
            let pos = self.current.pos;
            self.advance()?;
            Ok(pos)
        } else {
            self.error(format!("expected {c:?}"))
        }
    }

    fn name(&mut self) -> Result<(String, Pos), ParseError> {
        let token = self.advance()?;
        match token.tok {
            Tok::Name(name) => Ok((name, token.pos)),
            _ => Err(ParseError {
                message: "expected name".to_string(),
                pos: token.pos,
            }),
        }
    }

    fn eat_name(&mut self, keyword: &str) -> Result<bool, ParseError> {
        if matches!(&self.current.tok, Tok::Name(name) if name == keyword) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_document(&mut self) -> Result<Document, ParseError> {
        let mut operations = Vec::new();
        let mut fragments = Vec::new();
        while !matches!(self.current.tok, Tok::Eof) {
            if self.is_punct('{') {
                let pos = self.pos();
                let selection_set = self.parse_selection_set()?;
                operations.push(Operation {
                    operation_type: OperationType::Query,
                    name: None,
                    variable_defs: Vec::new(),
                    selection_set,
                    pos,
                });
                continue;
            }
            match &self.current.tok {
                Tok::Name(name) if name == "fragment" => {
                    fragments.push(self.parse_fragment()?);
                }
                Tok::Name(name)
                    if matches!(name.as_str(), "query" | "mutation" | "subscription") =>
                {
                    operations.push(self.parse_operation()?);
                }
                _ => return self.error("expected operation or fragment definition"),
            }
        }
        if operations.is_empty() {
            return self.error("expected an operation");
        }
        Ok(Document {
            operations,
            fragments,
        })
    }

    fn parse_operation(&mut self) -> Result<Operation, ParseError> {
        let (kind, pos) = self.name()?;
        let operation_type = match kind.as_str() {
            "query" => OperationType::Query,
            "mutation" => OperationType::Mutation,
            "subscription" => OperationType::Subscription,
            _ => unreachable!("caller checked keyword"),
        };
        let name = if matches!(&self.current.tok, Tok::Name(_)) {
            Some(self.name()?.0)
        } else {
            None
        };
        let mut variable_defs = Vec::new();
        if self.eat_punct('(')? {
            while !self.is_punct(')') {
                if matches!(self.current.tok, Tok::Eof) {
                    return self.error("unterminated variable definitions");
                }
                self.expect_punct('$')?;
                let (var_name, var_pos) = self.name()?;
                self.expect_punct(':')?;
                let type_ref = self.parse_type()?;
                let default = if self.eat_punct('=')? {
                    Some(self.parse_value()?)
                } else {
                    None
                };
                self.parse_directives()?;
                variable_defs.push(VariableDef {
                    name: var_name,
                    type_ref,
                    default,
                    pos: var_pos,
                });
            }
            self.expect_punct(')')?;
        }
        self.parse_directives()?;
        let selection_set = self.parse_selection_set()?;
        Ok(Operation {
            operation_type,
            name,
            variable_defs,
            selection_set,
            pos,
        })
    }

    fn parse_fragment(&mut self) -> Result<Fragment, ParseError> {
        let (_, pos) = self.name()?;
        let (name, _) = self.name()?;
        if !self.eat_name("on")? {
            return self.error("expected \"on\" in fragment definition");
        }
        let (type_condition, _) = self.name()?;
        let directives = self.parse_directives()?;
        let selection_set = self.parse_selection_set()?;
        Ok(Fragment {
            name,
            type_condition,
            directives,
            selection_set,
            pos,
        })
    }

    fn parse_type(&mut self) -> Result<TypeRef, ParseError> {
        self.with_nesting(|parser| {
            let mut type_ref = if parser.eat_punct('[')? {
                let inner = parser.parse_type()?;
                parser.expect_punct(']')?;
                TypeRef {
                    named_type: inner.named_type,
                    non_null: false,
                    display: format!("[{}]", inner.display),
                }
            } else {
                let (name, _) = parser.name()?;
                TypeRef {
                    named_type: name.clone(),
                    non_null: false,
                    display: name,
                }
            };
            if parser.eat_punct('!')? {
                type_ref.non_null = true;
                type_ref.display.push('!');
            }
            Ok(type_ref)
        })
    }

    fn parse_selection_set(&mut self) -> Result<SelectionSet, ParseError> {
        self.with_nesting(|parser| {
            parser.expect_punct('{')?;
            let mut selections = Vec::new();
            while !parser.is_punct('}') {
                if matches!(parser.current.tok, Tok::Eof) {
                    return parser.error("unterminated selection set");
                }
                selections.push(parser.parse_selection()?);
            }
            parser.expect_punct('}')?;
            Ok(selections)
        })
    }

    fn parse_selection(&mut self) -> Result<Selection, ParseError> {
        if matches!(self.current.tok, Tok::Spread) {
            let pos = self.pos();
            self.advance()?;
            if matches!(&self.current.tok, Tok::Name(name) if name == "on") {
                self.advance()?;
                let (type_condition, _) = self.name()?;
                let directives = self.parse_directives()?;
                let selection_set = self.parse_selection_set()?;
                return Ok(Selection::InlineFragment(InlineFragment {
                    type_condition: Some(type_condition),
                    directives,
                    selection_set,
                    pos,
                }));
            }
            if self.is_punct('@') || self.is_punct('{') {
                let directives = self.parse_directives()?;
                let selection_set = self.parse_selection_set()?;
                return Ok(Selection::InlineFragment(InlineFragment {
                    type_condition: None,
                    directives,
                    selection_set,
                    pos,
                }));
            }
            let (name, _) = self.name()?;
            let directives = self.parse_directives()?;
            return Ok(Selection::FragmentSpread {
                name,
                directives,
                pos,
            });
        }
        let (first, first_pos) = self.name()?;
        let (alias, name, pos) = if self.eat_punct(':')? {
            let (name, name_pos) = self.name()?;
            (Some(first), name, name_pos)
        } else {
            (None, first, first_pos)
        };
        let args = if self.is_punct('(') {
            self.parse_arguments()?
        } else {
            Vec::new()
        };
        let directives = self.parse_directives()?;
        let selection_set = if self.is_punct('{') {
            self.parse_selection_set()?
        } else {
            Vec::new()
        };
        Ok(Selection::Field(Field {
            alias,
            name,
            args,
            directives,
            selection_set,
            pos,
        }))
    }

    fn parse_arguments(&mut self) -> Result<Vec<(String, AstValue)>, ParseError> {
        self.expect_punct('(')?;
        let mut args = Vec::new();
        let mut seen_names = HashSet::new();
        while !self.is_punct(')') {
            if matches!(self.current.tok, Tok::Eof) {
                return self.error("unterminated arguments");
            }
            let (name, pos) = self.name()?;
            if !seen_names.insert(name.clone()) {
                return Err(ParseError {
                    message: format!("duplicate argument \"{name}\""),
                    pos,
                });
            }
            self.expect_punct(':')?;
            let value = self.parse_value()?;
            args.push((name, value));
        }
        self.expect_punct(')')?;
        Ok(args)
    }

    fn parse_directives(&mut self) -> Result<Vec<Directive>, ParseError> {
        let mut directives = Vec::new();
        while self.is_punct('@') {
            let pos = self.pos();
            self.advance()?;
            let (name, _) = self.name()?;
            let args = if self.is_punct('(') {
                self.parse_arguments()?
            } else {
                Vec::new()
            };
            directives.push(Directive { name, args, pos });
        }
        Ok(directives)
    }

    fn parse_value(&mut self) -> Result<AstValue, ParseError> {
        self.with_nesting(|parser| {
            if parser.is_punct('$') {
                parser.advance()?;
                let (name, _) = parser.name()?;
                return Ok(AstValue::Variable(name));
            }
            match parser.current.tok.clone() {
                Tok::Int(value) => {
                    parser.advance()?;
                    Ok(AstValue::Int(value))
                }
                Tok::Float(value) => {
                    parser.advance()?;
                    Ok(AstValue::Float(value))
                }
                Tok::Str(value) => {
                    parser.advance()?;
                    Ok(AstValue::String(value))
                }
                Tok::Name(name) => {
                    parser.advance()?;
                    match name.as_str() {
                        "true" => Ok(AstValue::Bool(true)),
                        "false" => Ok(AstValue::Bool(false)),
                        "null" => Ok(AstValue::Null),
                        _ => Ok(AstValue::Enum(name)),
                    }
                }
                Tok::Punct('[') => {
                    parser.advance()?;
                    let mut values = Vec::new();
                    while !parser.is_punct(']') {
                        if matches!(parser.current.tok, Tok::Eof) {
                            return parser.error("unterminated list");
                        }
                        values.push(parser.parse_value()?);
                    }
                    parser.expect_punct(']')?;
                    Ok(AstValue::List(values))
                }
                Tok::Punct('{') => {
                    parser.advance()?;
                    let mut fields = Vec::new();
                    let mut seen_names = HashSet::new();
                    while !parser.is_punct('}') {
                        if matches!(parser.current.tok, Tok::Eof) {
                            return parser.error("unterminated input object");
                        }
                        let (name, pos) = parser.name()?;
                        if !seen_names.insert(name.clone()) {
                            return Err(ParseError {
                                message: format!("duplicate input field \"{name}\""),
                                pos,
                            });
                        }
                        parser.expect_punct(':')?;
                        let value = parser.parse_value()?;
                        fields.push((name, value));
                    }
                    parser.expect_punct('}')?;
                    Ok(AstValue::Object(fields))
                }
                _ => parser.error("expected value"),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{AstValue, OperationType, Selection, parse};

    #[test]
    fn parses_fragments_variables_and_directives() {
        let doc = parse(
            r#"
            query Q($name: String = "app") {
              package(name: $name) {
                ...Fields @include(if: true)
                tasks { ... on TaskSelection { length } }
              }
            }
            fragment Fields on Package { name }
            "#,
        )
        .unwrap();
        let op = &doc.operations[0];
        assert_eq!(op.operation_type, OperationType::Query);
        assert_eq!(op.name.as_deref(), Some("Q"));
        assert_eq!(op.variable_defs[0].name, "name");
        assert_eq!(doc.fragments[0].type_condition, "Package");
        let Selection::Field(package) = &op.selection_set[0] else {
            panic!("expected package field");
        };
        assert!(matches!(package.args[0].1, AstValue::Variable(_)));
        assert_eq!(package.selection_set.len(), 2);
    }

    #[test]
    fn retains_variable_type_references() {
        let doc = parse(r#"query($name: [Strng!]!) { package(name: $name) { name } }"#).unwrap();
        let def = &doc.operations[0].variable_defs[0];
        assert_eq!(def.type_ref.named_type, "Strng");
        assert!(def.type_ref.non_null);
        assert_eq!(def.type_ref.display, "[Strng!]!");
    }

    #[test]
    fn normalizes_block_string_values() {
        let doc = parse("{ package(name: \"\"\"\n    my-app\n    \"\"\") { name } }").unwrap();
        let Selection::Field(package) = &doc.operations[0].selection_set[0] else {
            panic!("expected package field");
        };
        assert!(matches!(
            &package.args[0].1,
            AstValue::String(value) if value == "my-app"
        ));

        let doc = parse("{ package(name: \"\"\"first\r\n  second\r\n\"\"\") { name } }").unwrap();
        let Selection::Field(package) = &doc.operations[0].selection_set[0] else {
            panic!("expected package field");
        };
        assert!(matches!(
            &package.args[0].1,
            AstValue::String(value) if value == "first\nsecond"
        ));
    }

    #[test]
    fn rejects_deeply_nested_types() {
        let nested = format!(
            "{}String{}",
            "[".repeat(super::MAX_NESTING_DEPTH + 1),
            "]".repeat(super::MAX_NESTING_DEPTH + 1)
        );
        let query = format!("query($value: {nested}) {{ version }}");
        let error = parse(&query).unwrap_err();
        assert!(error.message.contains("deeply nested"), "{error}");
    }

    #[test]
    fn rejects_deeply_nested_selections() {
        let mut query = "value".to_string();
        for _ in 0..super::MAX_NESTING_DEPTH {
            query = format!("field {{ {query} }}");
        }
        let query = format!("{{ {query} }}");
        let error = parse(&query).unwrap_err();
        assert!(error.message.contains("deeply nested"), "{error}");
    }

    #[test]
    fn rejects_deeply_nested_input_values() {
        let nested = format!(
            "{}1{}",
            "[".repeat(super::MAX_NESTING_DEPTH + 1),
            "]".repeat(super::MAX_NESTING_DEPTH + 1)
        );
        let query = format!("{{ packages(filter: {nested}) {{ length }} }}");
        let error = parse(&query).unwrap_err();
        assert!(error.message.contains("deeply nested"), "{error}");
    }

    #[test]
    fn rejects_duplicate_argument_names() {
        let error = parse(r#"{ package(name: "a", name: "b") { name } }"#).unwrap_err();
        assert!(
            error.message.contains("duplicate argument \"name\""),
            "{error}"
        );

        let error =
            parse(r#"{ package(name: "a") @include(if: true, if: false) { name } }"#).unwrap_err();
        assert!(
            error.message.contains("duplicate argument \"if\""),
            "{error}"
        );
    }

    #[test]
    fn rejects_duplicate_input_object_fields() {
        let error = parse(
            r#"{ packages(filter: {equal: {field: NAME, value: 1}, equal: {field: NAME, value: 2}}) { length } }"#,
        )
        .unwrap_err();
        assert!(
            error.message.contains("duplicate input field \"equal\""),
            "{error}"
        );
    }
}
