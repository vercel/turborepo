//! The small Go-template subset that aqua registry recipes use.

use std::collections::HashMap;

use super::version::Versioning;

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Key(String),
    Str(String),
    Func(String),
    Whitespace,
    Pipe,
    LParen,
    RParen,
    Dot,
    Ident(String),
}

fn lex(code: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut code = code.trim();
    while !code.is_empty() {
        if code.starts_with(' ') {
            let end = code
                .chars()
                .enumerate()
                .find(|(_, c)| !c.is_whitespace())
                .map(|(i, _)| i);
            if let Some(end) = end {
                tokens.push(Token::Whitespace);
                code = &code[end..];
            } else {
                break;
            }
        } else if let Some(rest) = code.strip_prefix('(') {
            tokens.push(Token::LParen);
            code = rest;
        } else if let Some(rest) = code.strip_prefix(')') {
            tokens.push(Token::RParen);
            code = rest;
        } else if let Some(rest) = code.strip_prefix('|') {
            tokens.push(Token::Pipe);
            code = rest;
        } else if code.starts_with('"') {
            let mut found = false;
            for (end, _) in code[1..].match_indices('"') {
                let slash_count = code[1..=end]
                    .bytes()
                    .rev()
                    .take_while(|&b| b == b'\\')
                    .count();
                if slash_count % 2 == 0 {
                    tokens.push(Token::Str(code[1..=end].to_owned()));
                    code = &code[end + 2..];
                    found = true;
                    break;
                }
            }
            if !found {
                return Err("unterminated string literal".into());
            }
        } else if let Some(first_end) = dotted_identifier_end(code) {
            if matches!(tokens.last(), Some(Token::RParen)) {
                tokens.push(Token::Dot);
                tokens.push(Token::Ident(code[1..first_end].to_owned()));
            } else {
                tokens.push(Token::Key(code[1..first_end].to_owned()));
            }
            code = &code[first_end..];
            while let Some(end) = dotted_identifier_end(code) {
                tokens.push(Token::Dot);
                tokens.push(Token::Ident(code[1..end].to_owned()));
                code = &code[end..];
            }
        } else if code.starts_with('.') {
            tokens.push(Token::Dot);
            code = &code[1..];
        } else {
            let end = code
                .chars()
                .enumerate()
                .find(|(_, c)| !c.is_alphanumeric() && *c != '_' && *c != '-')
                .map(|(i, _)| i)
                .unwrap_or(code.len());
            if end > 0 {
                tokens.push(Token::Func(code[..end].to_owned()));
                code = &code[end..];
            } else {
                return Err(match code.chars().next() {
                    Some(c) => format!("unexpected character: {c}"),
                    None => "unexpected character".into(),
                });
            }
        }
    }
    Ok(tokens)
}

fn dotted_identifier_end(code: &str) -> Option<usize> {
    let rest = code.strip_prefix('.')?;
    let first = rest.chars().next()?;
    if !first.is_alphabetic() {
        return None;
    }
    Some(1 + identifier_len(rest))
}

fn identifier_len(code: &str) -> usize {
    code.char_indices()
        .find(|(_, c)| !c.is_alphanumeric() && *c != '_')
        .map(|(i, _)| i)
        .unwrap_or(code.len())
}

#[derive(Debug, Clone)]
enum Expr {
    Var(String),
    Literal(String),
    FuncCall(String, Vec<Expr>),
    PropertyAccess(Box<Expr>, String),
    Pipe(Box<Expr>, Box<Expr>),
}

fn parse_tokens(tokens: &[Token]) -> Result<Expr, String> {
    let mut tokens = tokens.iter().peekable();
    parse_pipe(&mut tokens)
}

fn parse_pipe(
    tokens: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>,
) -> Result<Expr, String> {
    let mut left = parse_primary(tokens)?;
    skip_whitespace(tokens);
    while matches!(tokens.peek(), Some(Token::Pipe)) {
        tokens.next();
        skip_whitespace(tokens);
        let right = parse_primary(tokens)?;
        left = Expr::Pipe(Box::new(left), Box::new(right));
        skip_whitespace(tokens);
    }
    Ok(left)
}

fn parse_primary(
    tokens: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>,
) -> Result<Expr, String> {
    skip_whitespace(tokens);
    let token = tokens.next().ok_or("unexpected end of expression")?;
    let expr = match token {
        Token::Key(k) => Expr::Var(k.clone()),
        Token::Str(s) => Expr::Literal(s.clone()),
        Token::LParen => {
            skip_whitespace(tokens);
            let inner = parse_pipe(tokens)?;
            skip_whitespace(tokens);
            if !matches!(tokens.next(), Some(Token::RParen)) {
                return Err("expected closing parenthesis".into());
            }
            inner
        }
        Token::Func(f) => {
            let mut args = Vec::new();
            loop {
                skip_whitespace(tokens);
                match tokens.peek() {
                    None | Some(Token::Pipe) | Some(Token::RParen) => break,
                    Some(Token::Dot) | Some(Token::Ident(_)) => break,
                    _ => args.push(parse_arg(tokens)?),
                }
            }
            Expr::FuncCall(f.clone(), args)
        }
        _ => return Err("unexpected token".into()),
    };
    parse_property_chain(tokens, expr)
}

fn parse_arg(
    tokens: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>,
) -> Result<Expr, String> {
    skip_whitespace(tokens);
    match tokens.peek() {
        Some(Token::LParen) => {
            tokens.next();
            skip_whitespace(tokens);
            let expr = parse_pipe(tokens)?;
            skip_whitespace(tokens);
            if !matches!(tokens.next(), Some(Token::RParen)) {
                return Err("expected closing parenthesis".into());
            }
            parse_property_chain(tokens, expr)
        }
        Some(Token::Key(k)) => {
            let expr = Expr::Var(k.clone());
            tokens.next();
            parse_property_chain(tokens, expr)
        }
        Some(Token::Str(s)) => {
            let expr = Expr::Literal(s.clone());
            tokens.next();
            Ok(expr)
        }
        _ => Err("expected argument".into()),
    }
}

fn parse_property_chain(
    tokens: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>,
    mut expr: Expr,
) -> Result<Expr, String> {
    while matches!(tokens.peek(), Some(Token::Dot)) {
        tokens.next();
        skip_whitespace(tokens);
        if let Some(Token::Ident(prop)) = tokens.next() {
            expr = Expr::PropertyAccess(Box::new(expr), prop.clone());
        } else {
            return Err("expected identifier after dot".into());
        }
    }
    Ok(expr)
}

fn skip_whitespace(tokens: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>) {
    while matches!(tokens.peek(), Some(Token::Whitespace)) {
        tokens.next();
    }
}

#[derive(Clone, Debug)]
enum Value {
    Str(String),
    SemVer {
        major: u32,
        minor: u32,
        patch: u32,
        original: String,
    },
}

impl Value {
    fn as_string(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::SemVer { original, .. } => original.clone(),
        }
    }

    fn property(&self, prop: &str) -> Result<String, String> {
        match self {
            Value::Str(_) => Err("cannot access property on string".into()),
            Value::SemVer {
                major,
                minor,
                patch,
                ..
            } => match prop {
                "Major" => Ok(major.to_string()),
                "Minor" => Ok(minor.to_string()),
                "Patch" => Ok(patch.to_string()),
                _ => Err(format!("unknown semver property: {prop}")),
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum WordMode {
    Boundary,
    Lowercase,
    Uppercase,
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut first_word = true;
    for word in s.split(|c: char| !c.is_alphanumeric()) {
        let mut chars = word.char_indices().peekable();
        let mut init = 0;
        let mut mode = WordMode::Boundary;
        while let Some((i, c)) = chars.next() {
            if let Some(&(next_i, next)) = chars.peek() {
                let next_mode = if c.is_lowercase() {
                    WordMode::Lowercase
                } else if c.is_uppercase() {
                    WordMode::Uppercase
                } else {
                    mode
                };
                if next_mode == WordMode::Lowercase && next.is_uppercase() {
                    if !first_word {
                        out.push(' ');
                    }
                    capitalize_into(&word[init..next_i], &mut out);
                    first_word = false;
                    init = next_i;
                    mode = WordMode::Boundary;
                } else if mode == WordMode::Uppercase && c.is_uppercase() && next.is_lowercase() {
                    if !first_word {
                        out.push(' ');
                    } else {
                        first_word = false;
                    }
                    capitalize_into(&word[init..i], &mut out);
                    init = i;
                    mode = WordMode::Boundary;
                } else {
                    mode = next_mode;
                }
            } else {
                if !first_word {
                    out.push(' ');
                } else {
                    first_word = false;
                }
                capitalize_into(&word[init..], &mut out);
                break;
            }
        }
    }
    out
}

fn capitalize_into(s: &str, out: &mut String) {
    let mut chars = s.char_indices();
    if let Some((_, c)) = chars.next() {
        out.extend(c.to_uppercase());
        if let Some((i, _)) = chars.next() {
            lowercase_into(&s[i..], out);
        }
    }
}

fn lowercase_into(s: &str, out: &mut String) {
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{3a3}' && chars.peek().is_none() {
            out.push('\u{3c2}');
        } else {
            out.extend(c.to_lowercase());
        }
    }
}

struct Evaluator<'a> {
    ctx: &'a HashMap<String, String>,
}

impl Evaluator<'_> {
    fn eval(&self, expr: &Expr) -> Result<String, String> {
        Ok(self.eval_value(expr)?.as_string())
    }

    fn eval_value(&self, expr: &Expr) -> Result<Value, String> {
        match expr {
            Expr::Var(name) => self
                .ctx
                .get(name)
                .map(|value| Value::Str(value.clone()))
                .ok_or_else(|| format!("variable not found: {name}")),
            Expr::Literal(s) => Ok(Value::Str(s.clone())),
            Expr::FuncCall(func, args) => self.eval_func(func, args),
            Expr::PropertyAccess(expr, prop) => {
                if let Expr::Var(name) = &**expr {
                    let key = format!("{name}.{prop}");
                    if let Some(value) = self.ctx.get(&key) {
                        return Ok(Value::Str(value.clone()));
                    }
                }
                let value = self.eval_value(expr)?;
                Ok(Value::Str(value.property(prop)?))
            }
            Expr::Pipe(left, right) => {
                let input = self.eval_value(left)?;
                match &**right {
                    Expr::FuncCall(func, args) => {
                        let mut full = args.clone();
                        full.push(Expr::Literal(input.as_string()));
                        self.eval_func(func, &full)
                    }
                    _ => Err("can only pipe to function calls".into()),
                }
            }
        }
    }

    fn eval_func(&self, func: &str, args: &[Expr]) -> Result<Value, String> {
        let values = args
            .iter()
            .map(|arg| self.eval_value(arg))
            .collect::<Result<Vec<_>, _>>()?;
        match func {
            "semver" => {
                if values.len() != 1 {
                    return Err("semver requires exactly 1 argument".into());
                }
                let input = values[0].as_string();
                let clean = input.strip_prefix('v').unwrap_or(&input);
                let version = Versioning::parse(clean)
                    .ok_or_else(|| format!("invalid semver version: {input}"))?;
                Ok(Value::SemVer {
                    major: version.nth(0).unwrap_or(0),
                    minor: version.nth(1).unwrap_or(0),
                    patch: version.nth(2).unwrap_or(0),
                    original: clean.to_owned(),
                })
            }
            "title" => {
                if values.len() != 1 {
                    return Err("title requires exactly 1 argument".into());
                }
                Ok(Value::Str(title_case(&values[0].as_string())))
            }
            "trimV" => {
                if values.len() != 1 {
                    return Err("trimV requires exactly 1 argument".into());
                }
                let input = values[0].as_string();
                Ok(Value::Str(input.trim_start_matches('v').to_owned()))
            }
            "trimPrefix" => {
                if values.len() != 2 {
                    return Err("trimPrefix requires exactly 2 arguments".into());
                }
                let prefix = values[0].as_string();
                let text = values[1].as_string();
                Ok(Value::Str(
                    text.strip_prefix(&prefix).unwrap_or(&text).to_owned(),
                ))
            }
            "trimSuffix" => {
                if values.len() != 2 {
                    return Err("trimSuffix requires exactly 2 arguments".into());
                }
                let suffix = values[0].as_string();
                let text = values[1].as_string();
                Ok(Value::Str(
                    text.strip_suffix(&suffix).unwrap_or(&text).to_owned(),
                ))
            }
            "replace" => {
                if values.len() != 3 {
                    return Err("replace requires exactly 3 arguments".into());
                }
                let from = values[0].as_string();
                let to = values[1].as_string();
                let text = values[2].as_string();
                Ok(Value::Str(text.replace(&from, &to)))
            }
            _ => Err(format!("unknown function: {func}")),
        }
    }
}

pub(crate) fn render(tmpl: &str, ctx: &HashMap<String, String>) -> Result<String, String> {
    let mut result = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    let chars: Vec<char> = tmpl.chars().collect();
    let mut i = 0;
    let evaluator = Evaluator { ctx };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied().unwrap_or(' ');
        if !in_tag && c == '{' && next == '{' {
            in_tag = true;
            i += 1;
        } else if in_tag && c == '}' && next == '}' {
            in_tag = false;
            let tokens = lex(&tag)?;
            let ast = parse_tokens(&tokens)?;
            result += &evaluator.eval(&ast)?;
            tag.clear();
            i += 1;
        } else if in_tag {
            tag.push(c);
        } else {
            result.push(c);
        }
        i += 1;
    }
    Ok(result)
}
