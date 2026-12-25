//! A Dockerfile parser: parser directives (`# escape=`), line continuations,
//! comments, heredocs (`RUN <<EOF`, `COPY <<a <<b /dst/`), `--flags`, JSON
//! (exec) and shell forms, and Docker's variable substitution (`$VAR`,
//! `${VAR}`, `${VAR:-default}`, `${VAR:+alt}`, …).
//!
//! Never panics; instructions it cannot split are kept as shell-form text. An
//! expansion stops at [`MAX_EXPANSION`] bytes and the values it reads are held
//! against [`MAX_VAR_BYTES`]: `ENV A=$A$A` copies the previous value, so
//! neither would hold without a budget.

use std::collections::{BTreeMap, BTreeSet};

/// Maximum Dockerfile size read.
pub const MAX_FILE: usize = 4 * 1024 * 1024;

/// A here-document attached to an instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heredoc {
    /// The delimiter (`EOF`).
    pub name: String,
    /// The body (without the delimiter line), lines joined with `\n`.
    pub body: String,
}

/// Instruction arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Args {
    /// Exec form: `["npm", "run", "build"]`.
    Json(Vec<String>),
    /// Shell form: the text.
    Shell(String),
}

impl Args {
    /// Shell-form words (split on whitespace) or the JSON array.
    pub fn words(&self) -> Vec<String> {
        match self {
            Args::Json(v) => v.clone(),
            Args::Shell(s) => s.split_whitespace().map(str::to_string).collect(),
        }
    }
}

/// Splits an `ARG` instruction into `(name, default)` pairs. Defaults keep
/// their syntactic quotes and escapes for [`substitute_arg_default`].
pub fn arg_pairs(args: &Args, escape: char) -> Vec<(String, Option<String>)> {
    let words = match args {
        Args::Json(v) => v.clone(),
        Args::Shell(s) => arg_words(s, escape),
    };
    words
        .into_iter()
        .map(|w| match w.split_once('=') {
            Some((k, v)) => (unquote(k), Some(v.to_string())),
            None => (unquote(&w), None),
        })
        .collect()
}

/// Splits shell-form `ARG` arguments on unquoted and unescaped whitespace,
/// keeping quotes and escape sequences intact.
fn arg_words(s: &str, escape: char) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some('\'') => {
                cur.push(c);
                if c == '\'' {
                    quote = None;
                }
                i += 1;
            }
            Some(_) => {
                cur.push(c);
                if c == escape {
                    if let Some(&next) = chars.get(i + 1) {
                        cur.push(next);
                        i += 2;
                        continue;
                    }
                } else if c == '"' {
                    quote = None;
                }
                i += 1;
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                    cur.push(c);
                    have = true;
                    i += 1;
                } else if c == escape {
                    cur.push(c);
                    if let Some(&next) = chars.get(i + 1) {
                        cur.push(next);
                        i += 2;
                    } else {
                        i += 1;
                    }
                    have = true;
                } else if c.is_whitespace() {
                    if have {
                        out.push(std::mem::take(&mut cur));
                        have = false;
                    }
                    i += 1;
                } else {
                    cur.push(c);
                    have = true;
                    i += 1;
                }
            }
        }
    }
    if have {
        out.push(cur);
    }
    out
}

/// Names `substitute` can read from `s`: identifiers after `$` or `${`,
/// including nested defaults. It is a superset (escaped `$` included), which
/// is harmless for callers that copy or overlay the variables named.
pub fn referenced_vars(s: &str) -> BTreeSet<String> {
    let bytes = s.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let mut j = i + 1;
            if bytes.get(j) == Some(&b'{') {
                j += 1;
            }
            if bytes
                .get(j)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            {
                let start = j;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if let Some(name) = s.get(start..j) {
                    out.insert(name.to_string());
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// One instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    /// Uppercased keyword (`COPY`).
    pub keyword: String,
    /// Leading `--name[=value]` flags.
    pub flags: Vec<(String, Option<String>)>,
    /// Arguments after the flags.
    pub args: Args,
    /// Here-documents, in order.
    pub heredocs: Vec<Heredoc>,
    /// 1-based line of the instruction.
    pub line: usize,
}

impl Instruction {
    /// The value of flag `--name` (the last occurrence).
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| v.as_deref())
    }

    /// Every value of flag `--name`.
    pub fn flags_named(&self, name: &str) -> Vec<&str> {
        self.flags
            .iter()
            .filter(|(n, _)| n == name)
            .filter_map(|(_, v)| v.as_deref())
            .collect()
    }
}

/// A parsed Dockerfile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dockerfile {
    /// Instructions in order.
    pub instructions: Vec<Instruction>,
    /// The escape character (`\` or `` ` ``).
    pub escape: char,
}

/// Parses Dockerfile text.
pub fn parse(src: &str) -> Dockerfile {
    let src = if src.len() > MAX_FILE {
        let mut end = MAX_FILE;
        while !src.is_char_boundary(end) {
            end -= 1;
        }
        &src[..end]
    } else {
        src
    };
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let lines: Vec<&str> = src
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut escape = '\\';
    let mut i = 0;
    // Parser directives: `# key=value` lines at the very top.
    while i < lines.len() {
        let t = lines[i].trim();
        let Some(rest) = t.strip_prefix('#') else {
            break;
        };
        let Some((k, v)) = rest.split_once('=') else {
            break;
        };
        let k = k.trim().to_ascii_lowercase();
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric()) {
            break;
        }
        if k == "escape" {
            match v.trim() {
                "`" => escape = '`',
                "\\" => escape = '\\',
                _ => {}
            }
        }
        i += 1;
    }
    let mut out = Vec::new();
    while i < lines.len() {
        let first = lines[i];
        i += 1;
        let t = first.trim_start();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let line_no = i;
        // Join continuations (comment and empty lines inside are dropped).
        let mut logical = String::new();
        let mut cur = first.to_string();
        loop {
            let trimmed = cur.trim_end();
            if let Some(stripped) = trimmed.strip_suffix(escape) {
                logical.push_str(stripped);
                let mut next = None;
                while i < lines.len() {
                    let nx = lines[i];
                    i += 1;
                    let nt = nx.trim_start();
                    if nt.is_empty() || nt.starts_with('#') {
                        continue;
                    }
                    next = Some(nx.to_string());
                    break;
                }
                match next {
                    Some(n) => cur = n,
                    None => break,
                }
            } else {
                logical.push_str(&cur);
                break;
            }
        }
        let logical = logical.trim();
        let (kw, rest) = match logical.find(char::is_whitespace) {
            Some(p) => (&logical[..p], logical[p..].trim_start()),
            None => (logical, ""),
        };
        let keyword = kw.to_ascii_uppercase();
        // Flags.
        let mut flags = Vec::new();
        let mut rest = rest;
        while let Some(r) = rest.strip_prefix("--") {
            let end = r.find(char::is_whitespace).unwrap_or(r.len());
            let tok = &r[..end];
            match tok.split_once('=') {
                Some((n, v)) => flags.push((n.to_string(), Some(unquote(v)))),
                None => flags.push((tok.to_string(), None)),
            }
            rest = r[end..].trim_start();
        }
        // Heredocs.
        let mut heredocs = Vec::new();
        if matches!(keyword.as_str(), "RUN" | "COPY" | "ADD") {
            for (name, strip_tabs) in heredoc_markers(rest) {
                let mut body = Vec::new();
                while i < lines.len() {
                    let l = lines[i];
                    i += 1;
                    let cmp = if strip_tabs {
                        l.trim_start_matches('\t')
                    } else {
                        l
                    };
                    if cmp == name {
                        break;
                    }
                    body.push(if strip_tabs { cmp } else { l });
                }
                heredocs.push(Heredoc {
                    name,
                    body: body.join("\n"),
                });
            }
        }
        let args = if rest.starts_with('[') {
            match serde_json::from_str::<Vec<String>>(rest) {
                Ok(v) => Args::Json(v),
                Err(_) => Args::Shell(rest.to_string()),
            }
        } else {
            Args::Shell(rest.to_string())
        };
        out.push(Instruction {
            keyword,
            flags,
            args,
            heredocs,
            line: line_no,
        });
    }
    Dockerfile {
        instructions: out,
        escape,
    }
}

fn unquote(v: &str) -> String {
    let b = v.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// `<<EOF`, `<<-EOF`, `<<"EOF"`, `<<'EOF'` markers in an instruction line:
/// (name, strip leading tabs).
pub fn heredoc_markers(s: &str) -> Vec<(String, bool)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'<' && b[i + 1] == b'<' {
            if b.get(i + 2) == Some(&b'<') {
                i += 3;
                continue;
            }
            let mut j = i + 2;
            let strip = b.get(j) == Some(&b'-');
            if strip {
                j += 1;
            }
            let quote = match b.get(j) {
                Some(&q @ (b'"' | b'\'')) => {
                    j += 1;
                    Some(q)
                }
                _ => None,
            };
            let start = j;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            if j > start {
                let name = s[start..j].to_string();
                if let Some(q) = quote
                    && b.get(j) == Some(&q)
                {
                    j += 1;
                }
                out.push((name, strip));
            }
            i = j.max(i + 2);
            continue;
        }
        i += 1;
    }
    out
}

/// What a build variable holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VarValue {
    /// A known value.
    Known(String),
    /// Declared without a value (a bare `ARG` or a `--build-arg` with no
    /// value): Docker treats it as unset, so defaults apply.
    Unset,
    /// Its value was not retained (past the value budget or resolved from an
    /// unknown variable): any expansion that reads it is unknown.
    Unknown,
    /// Its value was not retained because an expansion overflowed the cap, but
    /// it is known to be non-empty.
    UnknownNonEmpty,
}

impl VarValue {
    /// The value, when known.
    pub fn known(&self) -> Option<&str> {
        match self {
            VarValue::Known(value) => Some(value),
            VarValue::Unset | VarValue::Unknown | VarValue::UnknownNonEmpty => None,
        }
    }
}

/// Build variables by name.
pub type BuildVars = BTreeMap<String, VarValue>;

/// Longest text one substitution may produce. A value copied once per reference
/// (`$A$A$A…`) would otherwise materialize as often as the argument names it.
pub const MAX_EXPANSION: usize = 64 * 1024;

/// Bytes of known build-variable values one analysis may hold.
pub const MAX_VAR_BYTES: usize = 1024 * 1024;

/// Short values (task names, paths, flags) use a separate bounded budget so a
/// full aggregate budget does not discard them.
pub const MAX_SMALL_VAR_BYTES: usize = 1024;
/// Total bytes short build-variable values one analysis may hold.
pub const MAX_SMALL_VAR_TOTAL: usize = 64 * 1024;

/// A substituted instruction argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Substitution {
    /// The text, with unknown variables kept as `${NAME}`. Partial when
    /// [`Substitution::overflow`].
    pub text: String,
    /// Names of the variables whose value is unknown.
    pub unknown: Vec<String>,
    /// The text passed [`MAX_EXPANSION`]: it is not the argument's value.
    pub overflow: bool,
    /// The expansion stopped at the nesting limit: `text` keeps unevaluated
    /// syntax and is not the argument's value.
    pub depth_limited: bool,
    /// The expansion is guaranteed to be non-empty even when its exact value
    /// is unknown (known text or a value known non-empty was contributed).
    pub nonempty: bool,
}

impl Substitution {
    /// No unknown variable, no overflow and no unevaluated syntax: `text` is
    /// the argument's value.
    pub fn known(&self) -> bool {
        self.unknown.is_empty() && !self.overflow && !self.depth_limited
    }

    /// The known text to keep for an `ARG` default, or `None` when the default
    /// reads an unknown variable or overflows the cap: the assigned value is
    /// then unknown, not literal `${…}` text.
    pub fn arg_default(self) -> Option<String> {
        self.known().then_some(self.text)
    }
}

/// What build variables may still hold, so that a file cannot grow their values
/// past [`MAX_VAR_BYTES`].
#[derive(Debug)]
pub struct VarBudget {
    held: usize,
    small_held: usize,
}

impl VarBudget {
    /// The whole budget, for one analysis.
    pub fn new() -> VarBudget {
        VarBudget {
            held: 0,
            small_held: 0,
        }
    }

    /// Pays for a known value of `len` bytes, or says it does not fit.
    pub fn take(&mut self, len: usize) -> bool {
        if len <= MAX_SMALL_VAR_BYTES {
            return match self.small_held.checked_add(len) {
                Some(held) if held <= MAX_SMALL_VAR_TOTAL => {
                    self.small_held = held;
                    true
                }
                _ => false,
            };
        }
        match self.held.checked_add(len) {
            Some(held) if held <= MAX_VAR_BYTES => {
                self.held = held;
                true
            }
            _ => false,
        }
    }

    /// Gives back the bytes of a value that was dropped.
    pub fn refund(&mut self, len: usize) {
        if len <= MAX_SMALL_VAR_BYTES {
            self.small_held = self.small_held.saturating_sub(len);
        } else {
            self.held = self.held.saturating_sub(len);
        }
    }
}

impl Default for VarBudget {
    fn default() -> VarBudget {
        VarBudget::new()
    }
}

/// Docker variable substitution. The text keeps unknown variables as
/// `${NAME}`; an expansion past [`MAX_EXPANSION`] stops and is reported as
/// [`Substitution::overflow`].
pub fn substitute(s: &str, vars: &BuildVars, escape: char) -> Substitution {
    substitute_limited(s, vars, escape, MAX_EXPANSION)
}

/// Like [`substitute`] with an explicit output cap. Trailing bindings in an
/// overflowing `ENV` use a cap of [`MAX_SMALL_VAR_BYTES`] so their work is
/// bounded by the binding count in the file without a separate work allowance.
pub fn substitute_limited(s: &str, vars: &BuildVars, escape: char, limit: usize) -> Substitution {
    let mut unknown = Vec::new();
    let mut nonempty = false;
    let mut depth_limited = false;
    let mut out = Capped::new(s.len(), limit);
    let complete = subst_into(
        s,
        vars,
        escape,
        &mut unknown,
        &mut depth_limited,
        &mut nonempty,
        0,
        &mut out,
        false,
        None,
    );
    Substitution {
        text: out.text,
        unknown,
        overflow: !complete,
        depth_limited,
        nonempty,
    }
}

/// The text an expansion appends to, holding at most `limit` bytes: a push
/// past the cap fails instead of growing it.
struct Capped {
    text: String,
    limit: usize,
}

impl Capped {
    fn new(hint: usize, limit: usize) -> Capped {
        Capped {
            text: String::with_capacity(hint.min(limit)),
            limit,
        }
    }

    fn push(&mut self, s: &str) -> bool {
        if self.text.len() + s.len() > self.limit {
            return false;
        }
        self.text.push_str(s);
        true
    }

    fn push_char(&mut self, c: char) -> bool {
        if self.text.len() + c.len_utf8() > self.limit {
            return false;
        }
        self.text.push(c);
        true
    }
}

/// Expands `s` into `out`, saying whether the whole of it fit. A nested
/// default (`${A:-$B$B}`) appends to the same `out`, so the cap covers the
/// whole expansion.
#[allow(clippy::too_many_arguments)]
fn subst_into(
    s: &str,
    vars: &BuildVars,
    escape: char,
    unknown: &mut Vec<String>,
    depth_limited: &mut bool,
    nonempty: &mut bool,
    depth: usize,
    out: &mut Capped,
    lexical: bool,
    initial_quote: Option<char>,
) -> bool {
    if !lexical && !s.contains('$') {
        if !s.is_empty() {
            *nonempty = true;
        }
        return out.push(s);
    }
    if depth > 8 {
        // Unevaluated syntax may expand to nothing; do not claim it is
        // non-empty, and mark the substitution incomplete.
        *depth_limited = true;
        return out.push(s);
    }
    let chars: Vec<char> = s.chars().collect();
    let mut quote = initial_quote;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if lexical {
            if quote == Some('\'') {
                if c == '\'' {
                    quote = None;
                } else {
                    *nonempty = true;
                    if !out.push_char(c) {
                        return false;
                    }
                }
                i += 1;
                continue;
            }
            if c == escape {
                let next = chars.get(i + 1).copied();
                if quote == Some('"') {
                    match next {
                        Some(n) if n == '$' || n == '"' || n == escape => {
                            *nonempty = true;
                            if !out.push_char(n) {
                                return false;
                            }
                            i += 2;
                            continue;
                        }
                        Some('\n') => {
                            i += 2;
                            continue;
                        }
                        _ => {
                            // Inside double quotes Docker only treats escapes
                            // of `$`, `"`, the escape char, and newline as
                            // special; an ordinary backslash stays literal.
                            *nonempty = true;
                            if !out.push_char(escape) {
                                return false;
                            }
                            i += 1;
                            continue;
                        }
                    }
                }
                *nonempty = true;
                if !out.push_char(next.unwrap_or(escape)) {
                    return false;
                }
                i += if next.is_some() { 2 } else { 1 };
                continue;
            }
            if c == '"' && quote == Some('"') {
                quote = None;
                i += 1;
                continue;
            }
            if quote.is_none() && (c == '"' || c == '\'') {
                quote = Some(c);
                i += 1;
                continue;
            }
        }
        if c == escape && chars.get(i + 1) == Some(&'$') {
            *nonempty = true;
            if !out.push_char('$') {
                return false;
            }
            i += 2;
            continue;
        }
        if c != '$' {
            *nonempty = true;
            if !out.push_char(c) {
                return false;
            }
            i += 1;
            continue;
        }
        match chars.get(i + 1) {
            Some('{') => {
                // Matching `}` (nested `${` in defaults allowed).
                let mut depth_b = 0;
                let mut j = i + 2;
                let mut end = None;
                while j < chars.len() {
                    match chars[j] {
                        '{' => depth_b += 1,
                        '}' if depth_b == 0 => {
                            end = Some(j);
                            break;
                        }
                        '}' => depth_b -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                let Some(end) = end else {
                    let rest: String = chars[i..].iter().collect();
                    return out.push(&rest);
                };
                let inner: String = chars[i + 2..end].iter().collect();
                let name_len = inner
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                let name = &inner[..name_len];
                let modifier = &inner[name_len..];
                let declared = vars.get(name);
                let val = declared.and_then(VarValue::known);
                let set = matches!(
                    declared,
                    Some(VarValue::Known(_) | VarValue::UnknownNonEmpty)
                );
                let value_nonempty = matches!(declared, Some(VarValue::UnknownNonEmpty))
                    || val.is_some_and(|v| !v.is_empty());
                // A variable held unknown may be any text, so any expansion of
                // it is unknown. An overflowing variable is known non-empty, so
                // its `:+`/`+` result is the default. Unset variables fall
                // through to the operator rules, which apply their default.
                let fit = if matches!(declared, Some(VarValue::UnknownNonEmpty)) {
                    if let Some(w) = modifier.strip_prefix(":+") {
                        subst_into(
                            w,
                            vars,
                            escape,
                            unknown,
                            depth_limited,
                            nonempty,
                            depth + 1,
                            out,
                            lexical,
                            quote,
                        )
                    } else if let Some(w) = modifier.strip_prefix('+') {
                        subst_into(
                            w,
                            vars,
                            escape,
                            unknown,
                            depth_limited,
                            nonempty,
                            depth + 1,
                            out,
                            lexical,
                            quote,
                        )
                    } else {
                        // Pattern removal (`#`, `%`, `/`) can empty a
                        // non-empty value; other unknown reads stay non-empty.
                        if !modifier.starts_with(['#', '%', '/']) {
                            *nonempty = true;
                        }
                        unknown.push(name.to_string());
                        out.push(&format!("${{{inner}}}"))
                    }
                } else if matches!(declared, Some(VarValue::Unknown)) {
                    unknown.push(name.to_string());
                    out.push(&format!("${{{inner}}}"))
                } else if let Some(w) = modifier.strip_prefix(":-") {
                    if value_nonempty {
                        if !val.unwrap_or_default().is_empty() {
                            *nonempty = true;
                        }
                        out.push(val.unwrap_or_default())
                    } else {
                        subst_into(
                            w,
                            vars,
                            escape,
                            unknown,
                            depth_limited,
                            nonempty,
                            depth + 1,
                            out,
                            lexical,
                            quote,
                        )
                    }
                } else if let Some(w) = modifier.strip_prefix('-') {
                    if set {
                        if !val.unwrap_or_default().is_empty() {
                            *nonempty = true;
                        }
                        out.push(val.unwrap_or_default())
                    } else {
                        subst_into(
                            w,
                            vars,
                            escape,
                            unknown,
                            depth_limited,
                            nonempty,
                            depth + 1,
                            out,
                            lexical,
                            quote,
                        )
                    }
                } else if let Some(w) = modifier.strip_prefix(":+") {
                    if value_nonempty {
                        subst_into(
                            w,
                            vars,
                            escape,
                            unknown,
                            depth_limited,
                            nonempty,
                            depth + 1,
                            out,
                            lexical,
                            quote,
                        )
                    } else {
                        true
                    }
                } else if let Some(w) = modifier.strip_prefix('+') {
                    if set {
                        subst_into(
                            w,
                            vars,
                            escape,
                            unknown,
                            depth_limited,
                            nonempty,
                            depth + 1,
                            out,
                            lexical,
                            quote,
                        )
                    } else {
                        true
                    }
                } else if modifier.is_empty()
                    || modifier.starts_with(":?")
                    || modifier.starts_with('?')
                {
                    match val {
                        Some(v) => {
                            if !v.is_empty() {
                                *nonempty = true;
                            }
                            out.push(v)
                        }
                        None => {
                            unknown.push(name.to_string());
                            out.push(&format!("${{{name}}}"))
                        }
                    }
                } else {
                    // `#`, `%`, `/` pattern operators: not modelled.
                    unknown.push(name.to_string());
                    out.push(&format!("${{{inner}}}"))
                };
                if !fit {
                    return false;
                }
                i = end + 1;
            }
            Some(&n) if n.is_ascii_alphabetic() || n == '_' => {
                let mut j = i + 1;
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                let name: String = chars[i + 1..j].iter().collect();
                if matches!(vars.get(&name), Some(VarValue::UnknownNonEmpty)) {
                    *nonempty = true;
                }
                match vars.get(&name).and_then(VarValue::known) {
                    Some(v) => {
                        if !v.is_empty() {
                            *nonempty = true;
                        }
                        if !out.push(v) {
                            return false;
                        }
                    }
                    None => {
                        if !out.push(&format!("${{{name}}}")) {
                            return false;
                        }
                        unknown.push(name);
                    }
                }
                i = j;
            }
            _ => {
                if !out.push_char('$') {
                    return false;
                }
                i += 1;
            }
        }
    }
    true
}

/// Docker substitution for an `ARG` default whose syntactic quotes and escapes
/// are still present: quotes are removed, escaped and single-quoted dollars
/// stay literal, and variables expand only where Docker expands them.
pub fn substitute_arg_default(s: &str, vars: &BuildVars, escape: char) -> Substitution {
    let mut unknown = Vec::new();
    let mut nonempty = false;
    let mut depth_limited = false;
    let mut out = Capped::new(s.len(), MAX_EXPANSION);
    let complete = subst_into(
        s,
        vars,
        escape,
        &mut unknown,
        &mut depth_limited,
        &mut nonempty,
        0,
        &mut out,
        true,
        None,
    );
    Substitution {
        text: out.text,
        unknown,
        overflow: !complete,
        depth_limited,
        nonempty,
    }
}

/// Splits `ENV`/`LABEL` arguments into pairs: `K=V K2="v 2"` or the legacy `K
/// value…`.
pub fn env_pairs(s: &str) -> Vec<(String, String)> {
    let s = s.trim();
    let first_ws = s.find(char::is_whitespace).unwrap_or(s.len());
    if !s[..first_ws].contains('=') {
        // Legacy form.
        return vec![(s[..first_ws].to_string(), s[first_ws..].trim().to_string())];
    }
    let mut out = Vec::new();
    for w in shell_words(s) {
        if let Some((k, v)) = w.split_once('=') {
            out.push((k.to_string(), v.to_string()));
        }
    }
    out
}

/// Whitespace-separated words with `"…"`/`'…'` quoting and `\` escapes.
pub fn shell_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' | '\'' => {
                have = true;
                for d in it.by_ref() {
                    if d == c {
                        break;
                    }
                    cur.push(d);
                }
            }
            '\\' => {
                have = true;
                if let Some(d) = it.next() {
                    cur.push(d);
                }
            }
            c if c.is_whitespace() => {
                if have {
                    out.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                have = true;
                cur.push(c);
            }
        }
    }
    if have {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_continuations_flags() {
        let d = parse(
            "# syntax=docker/dockerfile:1\n# escape=\\\nFROM --platform=$BUILDPLATFORM node:20 AS \
             build\n# comment\nRUN apt-get update && \\\n  # inner comment\n  apt-get install -y \
             git\nCOPY --from=build --chown=node:node /app/dist ./dist\nCMD [\"node\", \
             \"dist/index.js\"]\n",
        );
        let i = &d.instructions;
        assert_eq!(i.len(), 4);
        assert_eq!(i[0].keyword, "FROM");
        assert_eq!(i[0].flag("platform"), Some("$BUILDPLATFORM"));
        assert_eq!(i[0].args, Args::Shell("node:20 AS build".into()));
        assert_eq!(
            i[1].args,
            Args::Shell("apt-get update &&   apt-get install -y git".into())
        );
        assert_eq!(i[2].flag("from"), Some("build"));
        assert_eq!(
            i[3].args,
            Args::Json(vec!["node".into(), "dist/index.js".into()])
        );
    }

    #[test]
    fn escape_directive() {
        let d = parse("# escape=`\nFROM mcr.microsoft.com/windows\nCOPY a.txt `\n  c:\\app\\\n");
        assert_eq!(d.escape, '`');
        assert_eq!(
            d.instructions[1].args,
            Args::Shell("a.txt   c:\\app\\".into())
        );
    }

    #[test]
    fn heredocs() {
        let d = parse(
            "FROM alpine\nRUN <<EOF\nset -e\npnpm install\nEOF\nCOPY <<-'A' <<B \
             /dst/\n\tone\n\tA\ntwo\nB\nRUN echo done\n",
        );
        let i = &d.instructions;
        assert_eq!(i.len(), 4);
        assert_eq!(
            i[1].heredocs,
            vec![Heredoc {
                name: "EOF".into(),
                body: "set -e\npnpm install".into()
            }]
        );
        assert_eq!(i[2].heredocs.len(), 2);
        assert_eq!(i[2].heredocs[0].body, "one");
        assert_eq!(i[2].heredocs[1].body, "two");
        assert_eq!(i[3].args, Args::Shell("echo done".into()));
    }

    #[test]
    fn substitution() {
        let mut v = BuildVars::new();
        v.insert("APP".into(), VarValue::Known("web".into()));
        v.insert("EMPTY".into(), VarValue::Known(String::new()));
        v.insert("NOVAL".into(), VarValue::Unset);
        let s = |x: &str| substitute(x, &v, '\\');
        assert_eq!(s("apps/$APP/x").text, "apps/web/x");
        assert_eq!(
            s("${APP}-${EMPTY:-d}-${UNSET:-u}-${APP:+alt}").text,
            "web-d-u-alt"
        );
        assert_eq!(s("\\$APP").text, "$APP");
        // An unset variable resolves its default.
        assert_eq!(s("${NOVAL:-d}").text, "d");
        assert_eq!(s("${NOVAL-d}").text, "d");
        assert_eq!(s("${NOVAL:+a}").text, "");
        assert_eq!(s("${NOVAL+a}").text, "");
        let e = s("$NOVAL/$UNSET");
        assert_eq!(e.text, "${NOVAL}/${UNSET}");
        assert_eq!(e.unknown, ["NOVAL", "UNSET"]);
        assert!(!e.overflow);
        assert!(!e.known());
    }

    #[test]
    fn expansion_past_the_cap_is_not_a_value() {
        let mut v = BuildVars::new();
        v.insert(
            "HALF".into(),
            VarValue::Known("x".repeat(MAX_EXPANSION / 2)),
        );
        let e = substitute("$HALF$HALF", &v, '\\');
        assert!(e.known());
        assert_eq!(e.text.len(), MAX_EXPANSION);
        let e = substitute("$HALF$HALF$HALF", &v, '\\');
        assert!(e.overflow);
        assert!(e.text.len() <= MAX_EXPANSION);
        let e = substitute(&"y".repeat(MAX_EXPANSION + 1), &v, '\\');
        assert!(e.overflow);
        assert!(e.text.len() <= MAX_EXPANSION);
        let e = substitute("${UNSET:-$HALF$HALF$HALF}", &v, '\\');
        assert!(e.overflow);
        assert!(e.text.len() <= MAX_EXPANSION);
    }

    #[test]
    fn a_modifier_of_an_unknown_value_is_unknown() {
        let mut v = BuildVars::new();
        v.insert("HIDDEN".into(), VarValue::Unknown);
        for src in ["${HIDDEN:-d}", "${HIDDEN-d}", "${HIDDEN:+a}", "${HIDDEN+a}"] {
            let e = substitute(src, &v, '\\');
            assert!(!e.known(), "{src}");
            assert_eq!(e.unknown, ["HIDDEN"], "{src}");
        }
        // A variable nowhere declared is empty in Docker: its default applies.
        let e = substitute("${UNSET:-d}", &v, '\\');
        assert!(e.known());
        assert_eq!(e.text, "d");
    }

    #[test]
    fn env_forms() {
        assert_eq!(
            env_pairs("A=1 B=\"two words\" C=x\\ y"),
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "x y".into())
            ]
        );
        assert_eq!(
            env_pairs("NODE_ENV production"),
            vec![("NODE_ENV".into(), "production".into())]
        );
    }

    #[test]
    fn arg_pairs_keep_quoting_context() {
        let d = parse("ARG A=\"$B\" C=\"two words\" D='x' E=a\\ b\n");
        assert_eq!(
            arg_pairs(&d.instructions[0].args, d.escape),
            vec![
                ("A".into(), Some("\"$B\"".into())),
                ("C".into(), Some("\"two words\"".into())),
                ("D".into(), Some("'x'".into())),
                ("E".into(), Some("a\\ b".into())),
            ]
        );
        let d = parse("# escape=`\nARG A=`$B\n");
        assert_eq!(
            arg_pairs(&d.instructions[0].args, d.escape),
            vec![("A".into(), Some("`$B".into()))]
        );
    }

    #[test]
    fn arg_defaults_remove_quotes_without_activating_literal_dollars() {
        let mut v = BuildVars::new();
        v.insert("EMPTY".into(), VarValue::Known(String::new()));
        v.insert("APP".into(), VarValue::Known("web".into()));
        let ev = |s: &str, escape: char| substitute_arg_default(s, &v, escape);
        assert_eq!(ev("\"$APP\"", '\\').text, "web");
        assert_eq!(ev("\"$EMPTY\"", '\\').text, "");
        assert_eq!(ev("\"two words\"", '\\').text, "two words");
        assert_eq!(ev("'x'", '\\').text, "x");
        // Escaped and single-quoted dollars stay literal, with their full text.
        for (raw, escape) in [
            ("\\$EMPTY", '\\'),
            ("'$EMPTY'", '\\'),
            ("\"\\$EMPTY\"", '\\'),
            ("`$EMPTY", '`'),
        ] {
            let e = ev(raw, escape);
            assert!(e.known(), "{raw}: {e:?}");
            assert_eq!(e.text, "$EMPTY", "{raw}");
            assert!(e.nonempty, "{raw}");
        }
        // A literal backslash before an active variable does not escape the `$`.
        assert_eq!(ev("\\\\$APP", '\\').text, "\\web");
        // Escaped whitespace stays one value.
        assert_eq!(ev("a\\ b", '\\').text, "a b");
    }

    #[test]
    fn arg_defaults_preserve_ordinary_double_quoted_backslashes() {
        let v = BuildVars::new();
        let ev = |s: &str, escape: char| substitute_arg_default(s, &v, escape);
        let e = ev("\"a\\b\"", '\\');
        assert!(e.known(), "{e:?}");
        assert_eq!(e.text, "a\\b");
        // Escaped quote, backslash and dollar still unescape normally.
        let e = ev("\"a\\\"b\\\\c\\$D\"", '\\');
        assert!(e.known(), "{e:?}");
        assert_eq!(e.text, "a\"b\\c$D");
        // Under a backtick escape directive, a backslash is ordinary.
        let e = ev("\"C:\\temp\"", '`');
        assert!(e.known(), "{e:?}");
        assert_eq!(e.text, "C:\\temp");
    }

    #[test]
    fn arg_defaults_lex_nested_fallback_quotes() {
        let mut v = BuildVars::new();
        v.insert("APP".into(), VarValue::Known("web".into()));
        let ev = |s: &str| substitute_arg_default(s, &v, '\\');
        let e = ev("${UNSET:-\"\"}");
        assert!(e.known(), "{e:?}");
        assert_eq!(e.text, "");
        assert!(!e.nonempty);
        let e = ev("${UNSET:-\"src/app\"}");
        assert!(e.known(), "{e:?}");
        assert_eq!(e.text, "src/app");
        assert!(e.nonempty);
        assert_eq!(ev("${UNSET:-\"$APP\"}").text, "web");
        assert_eq!(ev("${UNSET:-'$APP'}").text, "$APP");
        // Outer double quotes carry into the fallback: single quotes are literal.
        assert_eq!(ev("\"${UNSET:-'x'}\"").text, "'x'");
    }

    #[test]
    fn referenced_vars_include_nested_defaults() {
        assert_eq!(
            referenced_vars("${REGISTRY:-$FALLBACK}/${IMAGE}:$TAG")
                .into_iter()
                .collect::<Vec<_>>(),
            vec![
                "FALLBACK".to_string(),
                "IMAGE".to_string(),
                "REGISTRY".to_string(),
                "TAG".to_string(),
            ]
        );
    }

    /// Unevaluated syntax at the nesting limit is not a known value and does
    /// not by itself guarantee a non-empty result.
    #[test]
    fn a_depth_limited_expansion_is_unknown_and_not_nonempty() {
        let mut v = BuildVars::new();
        v.insert("E".into(), VarValue::Known(String::new()));
        let mut inner = "$MISSING".to_string();
        for _ in 0..10 {
            inner = format!("${{E:-{inner}}}");
        }
        let e = substitute(&inner, &v, '\\');
        assert!(e.depth_limited);
        assert!(!e.known());
        assert!(!e.nonempty);
        // Independently evaluated text still guarantees non-emptiness.
        let e = substitute(&format!("prefix{inner}"), &v, '\\');
        assert!(e.depth_limited);
        assert!(!e.known());
        assert!(e.nonempty);
    }
}
