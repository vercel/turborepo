//! The subset of aqua's constraint expressions that the bundled registry uses:
//! string comparisons, boolean connectives, `in`, `semver`, and `trimPrefix`.

use super::version::{Requirement, Versioning, split_version_prefix};

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Eq,
    Ne,
    And,
    Or,
}

fn decode_escaped(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let ch = raw[i..].chars().next().ok_or("invalid unicode")?;
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
        let escaped = *bytes.get(i).ok_or("unterminated escape")?;
        i += 1;
        match escaped {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{0008}'),
            b'f' => out.push('\u{000C}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let hex = bytes.get(i..i + 4).ok_or("unterminated unicode escape")?;
                let hex = std::str::from_utf8(hex).map_err(|_| "invalid unicode escape")?;
                let first = u16::from_str_radix(hex, 16).map_err(|_| "invalid unicode escape")?;
                i += 4;
                let code = if (0xD800..=0xDBFF).contains(&first) {
                    if bytes.get(i..i + 2) != Some(b"\\u".as_slice()) {
                        return Err("unpaired unicode surrogate".into());
                    }
                    let hex = bytes
                        .get(i + 2..i + 6)
                        .ok_or("unterminated unicode escape")?;
                    let hex = std::str::from_utf8(hex).map_err(|_| "invalid unicode escape")?;
                    let second =
                        u16::from_str_radix(hex, 16).map_err(|_| "invalid unicode escape")?;
                    if !(0xDC00..=0xDFFF).contains(&second) {
                        return Err("unpaired unicode surrogate".into());
                    }
                    i += 6;
                    0x1_0000 + (((first as u32) - 0xD800) << 10) + ((second as u32) - 0xDC00)
                } else {
                    first as u32
                };
                out.push(char::from_u32(code).ok_or("invalid unicode escape")?);
            }
            _ => return Err("invalid escape".into()),
        }
    }
    Ok(out)
}

fn lex(code: &str) -> Result<Vec<Tok>, String> {
    let mut tokens = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'(' => {
                tokens.push(Tok::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Tok::RParen);
                i += 1;
            }
            b'[' => {
                tokens.push(Tok::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Tok::RBracket);
                i += 1;
            }
            b',' => {
                tokens.push(Tok::Comma);
                i += 1;
            }
            b'=' if bytes.get(i + 1) == Some(&b'=') => {
                tokens.push(Tok::Eq);
                i += 2;
            }
            b'!' if bytes.get(i + 1) == Some(&b'=') => {
                tokens.push(Tok::Ne);
                i += 2;
            }
            b'&' if bytes.get(i + 1) == Some(&b'&') => {
                tokens.push(Tok::And);
                i += 2;
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                tokens.push(Tok::Or);
                i += 2;
            }
            b'"' => {
                i += 1;
                let start = i;
                loop {
                    if i >= bytes.len() {
                        return Err("unterminated string literal".into());
                    }
                    match bytes[i] {
                        b'\\' => {
                            let escaped = *bytes.get(i + 1).ok_or("unterminated escape")?;
                            match escaped {
                                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                                    i += 2;
                                }
                                b'u' => {
                                    let hex = bytes
                                        .get(i + 2..i + 6)
                                        .ok_or("unterminated unicode escape")?;
                                    if !hex.iter().all(|b| b.is_ascii_hexdigit()) {
                                        return Err("invalid unicode escape".into());
                                    }
                                    i += 6;
                                }
                                _ => return Err("invalid escape".into()),
                            }
                        }
                        b'"' => {
                            let value = decode_escaped(&code[start..i])?;
                            tokens.push(Tok::Str(value));
                            i += 1;
                            break;
                        }
                        b'\n' | b'\r' => {
                            return Err("newline in string literal".into());
                        }
                        _ => i += 1,
                    }
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Tok::Word(code[start..i].to_owned()));
            }
            _ => return Err("unexpected character".into()),
        }
    }
    Ok(tokens)
}

#[derive(Debug)]
enum Expr {
    Bool(bool),
    Str(String),
    Var(String),
    Array(Vec<Expr>),
    Call(String, Vec<Expr>),
    Not(Box<Expr>),
    Op(Op, Box<Expr>, Box<Expr>),
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Eq,
    Ne,
    And,
    Or,
    In,
    NotIn,
    Contains,
    StartsWith,
    EndsWith,
    Matches,
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn parse(&mut self) -> Result<Expr, String> {
        let expr = self.parse_or()?;
        if self.pos != self.tokens.len() {
            return Err("trailing tokens".into());
        }
        Ok(expr)
    }

    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Tok> {
        let tok = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        tok
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some(Tok::Or))
            || matches!(self.peek(), Some(Tok::Word(w)) if w == "or")
        {
            self.next();
            let right = self.parse_and()?;
            left = Expr::Op(Op::Or, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_cmp()?;
        while matches!(self.peek(), Some(Tok::And))
            || matches!(self.peek(), Some(Tok::Word(w)) if w == "and")
        {
            self.next();
            let right = self.parse_cmp()?;
            left = Expr::Op(Op::And, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_cmp(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Some(Tok::Eq) => Some(Op::Eq),
                Some(Tok::Ne) => Some(Op::Ne),
                Some(Tok::Word(w)) => match w.as_str() {
                    "in" => Some(Op::In),
                    "not"
                        if matches!(
                            self.tokens.get(self.pos + 1),
                            Some(Tok::Word(next)) if next == "in"
                        ) =>
                    {
                        Some(Op::NotIn)
                    }
                    "contains" => Some(Op::Contains),
                    "startsWith" => Some(Op::StartsWith),
                    "endsWith" => Some(Op::EndsWith),
                    "matches" => Some(Op::Matches),
                    _ => None,
                },
                _ => None,
            };
            let Some(op) = op else { break };
            self.next();
            if matches!(op, Op::NotIn) {
                self.next();
            }
            let right = self.parse_unary()?;
            left = Expr::Op(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if matches!(self.peek(), Some(Tok::Word(w)) if w == "not") {
            self.next();
            let inner = self.parse_unary()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.next().ok_or("unexpected end of expression")? {
            Tok::Str(s) => Ok(Expr::Str(s)),
            Tok::LParen => {
                let expr = self.parse_or()?;
                if !matches!(self.next(), Some(Tok::RParen)) {
                    return Err("expected )".into());
                }
                Ok(expr)
            }
            Tok::LBracket => {
                let mut items = Vec::new();
                loop {
                    if matches!(self.peek(), Some(Tok::RBracket)) {
                        self.next();
                        break;
                    }
                    items.push(self.parse_or()?);
                    match self.next() {
                        Some(Tok::Comma) => {}
                        Some(Tok::RBracket) => break,
                        _ => return Err("expected , or ]".into()),
                    }
                }
                Ok(Expr::Array(items))
            }
            Tok::Word(w) if w == "true" => Ok(Expr::Bool(true)),
            Tok::Word(w) if w == "false" => Ok(Expr::Bool(false)),
            Tok::Word(w) => {
                if matches!(self.peek(), Some(Tok::LParen)) {
                    self.next();
                    let mut args = Vec::new();
                    if matches!(self.peek(), Some(Tok::RParen)) {
                        self.next();
                        return Ok(Expr::Call(w, args));
                    }
                    loop {
                        args.push(self.parse_or()?);
                        match self.next() {
                            Some(Tok::Comma) => {}
                            Some(Tok::RParen) => break,
                            _ => return Err("expected , or )".into()),
                        }
                    }
                    Ok(Expr::Call(w, args))
                } else {
                    Ok(Expr::Var(w))
                }
            }
            _ => Err("unexpected token".into()),
        }
    }
}

#[derive(Clone, Debug)]
enum Value {
    Bool(bool),
    Str(String),
    Array(Vec<Value>),
}

fn values_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Str(a), Value::Str(b)) => a == b,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| values_equal(a, b))
        }
        _ => false,
    }
}

struct Eval<'a> {
    version: &'a str,
    semver: Option<&'a Versioning>,
}

impl Eval<'_> {
    fn eval(&self, expr: &Expr) -> Result<Value, String> {
        match expr {
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Str(s) => Ok(Value::Str(s.clone())),
            Expr::Var(name) if name == "Version" => Ok(Value::Str(self.version.to_owned())),
            Expr::Var(name) => Err(format!("unknown variable: {name}")),
            Expr::Array(items) => Ok(Value::Array(
                items
                    .iter()
                    .map(|item| self.eval(item))
                    .collect::<Result<_, _>>()?,
            )),
            Expr::Call(name, args) => self.call(name, args),
            Expr::Not(inner) => match self.eval(inner)? {
                Value::Bool(b) => Ok(Value::Bool(!b)),
                _ => Err("invalid operand for not".into()),
            },
            Expr::Op(Op::And, left, right) => match self.eval(left)? {
                Value::Bool(false) => Ok(Value::Bool(false)),
                Value::Bool(true) => match self.eval(right)? {
                    Value::Bool(b) => Ok(Value::Bool(b)),
                    _ => Err("invalid operands for and".into()),
                },
                _ => Err("invalid operands for and".into()),
            },
            Expr::Op(Op::Or, left, right) => match self.eval(left)? {
                Value::Bool(true) => Ok(Value::Bool(true)),
                Value::Bool(false) => match self.eval(right)? {
                    Value::Bool(b) => Ok(Value::Bool(b)),
                    _ => Err("invalid operands for or".into()),
                },
                _ => Err("invalid operands for or".into()),
            },
            Expr::Op(op, left, right) => {
                let left = self.eval(left)?;
                let right = self.eval(right)?;
                match op {
                    Op::Eq => Ok(Value::Bool(values_equal(&left, &right))),
                    Op::Ne => Ok(Value::Bool(!values_equal(&left, &right))),
                    Op::In => {
                        let Value::Array(items) = right else {
                            return Err("invalid operands for in".into());
                        };
                        Ok(Value::Bool(
                            items.iter().any(|item| values_equal(&left, item)),
                        ))
                    }
                    Op::NotIn => {
                        let Value::Array(items) = right else {
                            return Err("invalid operands for not in".into());
                        };
                        Ok(Value::Bool(
                            !items.iter().any(|item| values_equal(&left, item)),
                        ))
                    }
                    Op::Contains => match (left, right) {
                        (Value::Str(a), Value::Str(b)) => Ok(Value::Bool(a.contains(&b))),
                        (Value::Array(items), value) => Ok(Value::Bool(
                            items.iter().any(|item| values_equal(item, &value)),
                        )),
                        _ => Err("invalid operands for contains".into()),
                    },
                    Op::StartsWith => match (left, right) {
                        (Value::Str(a), Value::Str(b)) => Ok(Value::Bool(a.starts_with(&b))),
                        _ => Err("invalid operands for startsWith".into()),
                    },
                    Op::EndsWith => match (left, right) {
                        (Value::Str(a), Value::Str(b)) => Ok(Value::Bool(a.ends_with(&b))),
                        _ => Err("invalid operands for endsWith".into()),
                    },
                    Op::Matches => match (left, right) {
                        (Value::Str(text), Value::Str(pattern)) => {
                            let regex =
                                regex::Regex::new(&pattern).map_err(|error| error.to_string())?;
                            Ok(Value::Bool(regex.is_match(&text)))
                        }
                        _ => Err("invalid operands for matches".into()),
                    },
                    Op::And | Op::Or => unreachable!(),
                }
            }
        }
    }

    fn call(&self, name: &str, args: &[Expr]) -> Result<Value, String> {
        let values = args
            .iter()
            .map(|arg| self.eval(arg))
            .collect::<Result<Vec<_>, _>>()?;
        match name {
            "semver" => {
                if values.len() != 1 {
                    return Err("semver() takes exactly one argument".into());
                }
                let Value::Str(requirements) = &values[0] else {
                    return Err("semver() takes a string argument".into());
                };
                let requirements = requirements
                    .replace(' ', "")
                    .split(',')
                    .map(Requirement::parse)
                    .collect::<Vec<_>>();
                if requirements.iter().any(Option::is_none) {
                    return Err("invalid semver requirement".into());
                }
                let Some(version) = self.semver else {
                    return Err("invalid version".into());
                };
                Ok(Value::Bool(requirements.iter().all(|requirement| {
                    requirement
                        .as_ref()
                        .is_some_and(|requirement| requirement.matches(version))
                })))
            }
            "trimPrefix" => {
                if values.is_empty() || values.len() > 2 {
                    return Err("trimPrefix() takes one or two arguments".into());
                }
                let Value::Str(text) = &values[0] else {
                    return Err("trimPrefix() takes a string as the first argument".into());
                };
                match values.get(1) {
                    Some(Value::Str(prefix)) => Ok(Value::Str(
                        text.strip_prefix(prefix).unwrap_or(text).to_owned(),
                    )),
                    None => Ok(Value::Str(text.clone())),
                    Some(_) => Err("trimPrefix() prefix must be a string".into()),
                }
            }
            _ => Err(format!("Unknown function: {name}")),
        }
    }
}

pub(crate) fn version_constraint_ok(constraint: &str, version: &str) -> bool {
    let Ok(tokens) = lex(constraint) else {
        return false;
    };
    let mut parser = Parser { tokens, pos: 0 };
    let Ok(expr) = parser.parse() else {
        return false;
    };
    let (_, clean) = split_version_prefix(version);
    let semver = Versioning::parse(&clean);
    let eval = Eval {
        version,
        semver: semver.as_ref(),
    };
    matches!(eval.eval(&expr), Ok(Value::Bool(true)))
}
