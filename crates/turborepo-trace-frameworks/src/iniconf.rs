//! Minimal ini and TOML table readers: what pytest's config files and uv's
//! workspace table need (string values and arrays of strings).

/// A config value: a string (ini, TOML string) or a TOML array of strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IniValue {
    /// A string.
    Str(String),
    /// An array.
    List(Vec<String>),
}

impl IniValue {
    /// Whitespace-separated items of a string, or the array items.
    pub fn list(&self) -> Vec<String> {
        match self {
            IniValue::Str(s) => s.split_whitespace().map(str::to_owned).collect(),
            IniValue::List(v) => v.clone(),
        }
    }

    /// Shell-split arguments (`addopts`).
    pub fn args(&self) -> Vec<String> {
        match self {
            IniValue::Str(s) => shell_split(s),
            IniValue::List(v) => v.iter().flat_map(|s| shell_split(s)).collect(),
        }
    }
}

/// POSIX-ish shell word splitting (quotes and backslashes).
pub(crate) fn shell_split(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut chars = s.chars();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                has = true;
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                    has = true;
                }
            }
            (None, c) if c.is_whitespace() => {
                if has || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if has || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The `key = value` pairs of ini section `name` (configparser style: `=` or
/// `:`, indented continuation lines, whole-line `#`/`;` comments). `None` if
/// the section is absent.
pub fn ini_section(text: &str, name: &str) -> Option<Vec<(String, IniValue)>> {
    let mut in_section = false;
    let mut found = false;
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') && !line.starts_with([' ', '\t']) {
            in_section = trimmed[1..trimmed.len() - 1].trim() == name;
            found |= in_section;
            continue;
        }
        if !in_section || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, v)) = out.last_mut() {
                v.push('\n');
                v.push_str(trimmed);
            }
            continue;
        }
        let split = line.find(['=', ':']);
        if let Some(i) = split {
            out.push((line[..i].trim().to_owned(), line[i + 1..].trim().to_owned()));
        }
    }
    found.then(|| {
        out.into_iter()
            .map(|(k, v)| (k, IniValue::Str(v)))
            .collect()
    })
}

/// A configuration larger than static tracing will read. Callers that can
/// record uncertainty should treat this as a failed analysis, not as an
/// absent table.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TomlBudgetExceeded;

/// Bytes of one TOML document static tracing will parse.
const MAX_TOML_BYTES: usize = 1024 * 1024;
/// Bytes of one continued value.
const MAX_VALUE_BYTES: usize = 256 * 1024;

/// The string and string-array values of TOML table `name` (dotted header).
/// Other value types are kept as their source text. `None` if the table is
/// absent. [`Err`] when `text` or a continued value exceeds the trace budget.
pub fn toml_table_limited(
    text: &str,
    name: &str,
) -> Result<Option<Vec<(String, IniValue)>>, TomlBudgetExceeded> {
    if text.len() > MAX_TOML_BYTES {
        return Err(TomlBudgetExceeded);
    }
    let mut lines = text.lines().peekable();
    let mut found = false;
    let mut out = Vec::new();
    let mut in_table = false;
    while let Some(line) = lines.next() {
        let t = line.trim();
        if t.starts_with('[') {
            let header = t.trim_start_matches('[').split(']').next().unwrap_or("");
            let header: String = header
                .split('.')
                .map(|p| p.trim().trim_matches('"'))
                .collect::<Vec<_>>()
                .join(".");
            in_table = !t.starts_with("[[") && header == name;
            found |= in_table;
            continue;
        }
        if !in_table || t.is_empty() || t.starts_with('#') {
            continue;
        }
        let Some(eq) = t.find('=') else {
            continue;
        };
        let key = t[..eq].trim().trim_matches('"').to_owned();
        let mut value = t[eq + 1..].trim().to_owned();
        if value.len() > MAX_VALUE_BYTES {
            return Err(TomlBudgetExceeded);
        }
        // Multi-line arrays and strings. Closure is tracked on the new line
        // only: rescanning the accumulated value is quadratic in its length.
        let mut cont = Continuation::start(&value);
        while cont.open() {
            let Some(next) = lines.next() else {
                break;
            };
            if value.len() + next.len() + 1 > MAX_VALUE_BYTES {
                return Err(TomlBudgetExceeded);
            }
            // A closer on its own line is not content. Keeping the joiner would
            // leave a trailing newline that the string literal does not have.
            if !cont.closer_only(next) {
                value.push('\n');
            }
            value.push_str(next);
            cont.feed(next);
        }
        out.push((key, toml_value(&value)));
    }
    Ok(found.then_some(out))
}

/// [`toml_table_limited`], with a budget failure reported as an absent table.
/// Prefer [`toml_table_limited`] where a failure must stay visible.
pub fn toml_table(text: &str, name: &str) -> Option<Vec<(String, IniValue)>> {
    toml_table_limited(text, name).ok().flatten()
}

/// How a continued TOML value is still open, updated one line at a time.
enum Continuation {
    Done,
    Triple { quote: char, tail: u8 },
    Brackets(BracketScan),
}

impl Continuation {
    fn start(value: &str) -> Self {
        if value.starts_with("\"\"\"") || value.starts_with("'''") {
            let quote = value.chars().next().unwrap_or('"');
            let mut c = Continuation::Triple { quote, tail: 0 };
            c.feed_triple(&value[3..]);
            c
        } else if value.starts_with('[') {
            let mut scan = BracketScan::default();
            scan.feed(value);
            Continuation::Brackets(scan)
        } else {
            Continuation::Done
        }
    }

    fn open(&self) -> bool {
        match self {
            Continuation::Done => false,
            Continuation::Triple { tail, .. } => *tail < 3,
            Continuation::Brackets(s) => s.depth > 0,
        }
    }

    /// A line that is only the closing triple quote, not more string content.
    fn closer_only(&self, line: &str) -> bool {
        let Continuation::Triple { quote, tail } = *self else {
            return false;
        };
        if tail >= 3 {
            return false;
        }
        let closer = if quote == '"' { "\"\"\"" } else { "'''" };
        line.trim() == closer
    }

    fn feed(&mut self, line: &str) {
        match self {
            Continuation::Done => {}
            Continuation::Triple { .. } => {
                // A newline is not a quote, so it breaks a closer split across lines.
                self.feed_triple("\n");
                self.feed_triple(line);
            }
            Continuation::Brackets(s) => s.feed(line),
        }
    }

    fn feed_triple(&mut self, s: &str) {
        let Continuation::Triple { quote, tail } = self else {
            return;
        };
        if *tail >= 3 {
            return;
        }
        for c in s.chars() {
            if c == *quote {
                *tail += 1;
                if *tail >= 3 {
                    return;
                }
            } else {
                *tail = 0;
            }
        }
    }
}

/// Bracket depth, quote, and comment state carried across lines.
#[derive(Default)]
struct BracketScan {
    depth: i32,
    quote: Option<char>,
    escape: bool,
}

impl BracketScan {
    fn feed(&mut self, line: &str) {
        for c in line.chars() {
            if self.escape {
                self.escape = false;
                continue;
            }
            match (self.quote, c) {
                (Some('"'), '\\') => self.escape = true,
                (Some(q), c) if c == q => self.quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => self.quote = Some(c),
                (None, '[') => self.depth += 1,
                (None, ']') => self.depth -= 1,
                (None, '#') => break,
                _ => {}
            }
        }
    }
}

fn toml_value(v: &str) -> IniValue {
    if v.starts_with('[') {
        let mut items = Vec::new();
        let mut rest = v;
        while let Some((s, after)) = next_toml_string(rest) {
            items.push(s);
            rest = after;
        }
        return IniValue::List(items);
    }
    match next_toml_string(v) {
        Some((s, _)) if v.starts_with(['"', '\'']) => IniValue::Str(s),
        _ => IniValue::Str(v.split('#').next().unwrap_or("").trim().to_owned()),
    }
}

/// The first TOML string literal in `v` and the text after it.
fn next_toml_string(v: &str) -> Option<(String, &str)> {
    let mut i = 0;
    let b = v.as_bytes();
    while i < b.len() {
        match b[i] {
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            q @ (b'"' | b'\'') => {
                let triple = v[i..].starts_with(if q == b'"' { "\"\"\"" } else { "'''" });
                let ql = if triple { 3 } else { 1 };
                let body = i + ql;
                let mut j = body;
                let mut s = String::new();
                while j < b.len() {
                    if q == b'"' && b[j] == b'\\' && j + 1 < b.len() {
                        let n = v[j + 1..].chars().next().unwrap_or('\\');
                        s.push(match n {
                            'n' => '\n',
                            't' => '\t',
                            other => other,
                        });
                        j += 1 + n.len_utf8();
                        continue;
                    }
                    let close = if triple {
                        v[j..].starts_with(if q == b'"' { "\"\"\"" } else { "'''" })
                    } else {
                        b[j] == q
                    };
                    if close {
                        let text = if triple {
                            s.trim_start_matches('\n').to_owned()
                        } else {
                            s
                        };
                        return Some((text, &v[j + ql..]));
                    }
                    let c = v[j..].chars().next().unwrap_or(' ');
                    s.push(c);
                    j += c.len_utf8();
                }
                return None;
            }
            _ => i += 1,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{IniValue, toml_table, toml_table_limited};

    #[test]
    fn multiline_array_and_string_close_without_rescanning() {
        let text = r#"
[tool.uv.workspace]
members = [
  "packages/*",
  "apps/*",
]
note = """
line
"""
"#;
        let t = toml_table(text, "tool.uv.workspace").unwrap();
        assert_eq!(
            t.iter().find(|(k, _)| k == "members").map(|(_, v)| v),
            Some(&IniValue::List(vec!["packages/*".into(), "apps/*".into()]))
        );
        assert_eq!(
            t.iter().find(|(k, _)| k == "note").map(|(_, v)| v),
            Some(&IniValue::Str("line".into()))
        );
    }

    #[test]
    fn an_oversized_document_is_a_budget_failure() {
        let text = format!("[t]\nk = \"{}\"\n", "x".repeat(2 * 1024 * 1024));
        assert!(toml_table_limited(&text, "t").is_err());
        assert!(toml_table(&text, "t").is_none());
    }
}
