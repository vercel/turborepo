//! Picomatch-subset globs compiled to `regex` patterns, shared by the runner
//! adapters and the file-system walker ([`crate::fsx`]).
//!
//! Syntax: `*`, `?`, `**`, `[...]`, `{a,b}` (nested), extglobs `?(...)`,
//! `*(...)`, `+(...)`, `@(...)`, plain groups `(a|b)`, and a leading `./`
//! (stripped). `*` matches dotfiles, as with `dot: true` in jest and vitest.
//! `!(...)` needs lookahead: it is approximated by `*` (over-matching), and
//! [`glob_to_regex`] reports it.

use regex::Regex;

/// A glob compiled to a regex. Returns the regex source (anchored) and whether
/// the translation over-approximates (`!(...)`).
pub fn glob_to_regex(glob: &str) -> (String, bool) {
    if glob.chars().count() > MAX_GLOB_CHARS {
        return ("^.*$".to_owned(), true);
    }
    let g = glob.strip_prefix("./").unwrap_or(glob);
    let mut approx = false;
    let mut work = 0usize;
    let body = glob_body(g, &mut approx, 0, &mut work);
    if work > MAX_GLOB_WORK {
        return ("^.*$".to_owned(), true);
    }
    (format!("^{body}$"), approx)
}

/// How deep groups (`(…)`, `{…}`, extglobs) of a glob may nest. A part nested
/// deeper is translated as "anything", an over-approximation.
const MAX_GLOB_NESTING: usize = 32;
/// Patterns longer than this are not translated: the result is "anything".
const MAX_GLOB_CHARS: usize = 4_096;
/// Characters visited, plus characters written, across one translation.
const MAX_GLOB_WORK: usize = 200_000;

fn glob_body(g: &str, approx: &mut bool, depth: usize, work: &mut usize) -> String {
    if depth > MAX_GLOB_NESTING || !charge_glob(work, g.chars().count(), approx) {
        *approx = true;
        return ".*".to_owned();
    }
    let b: Vec<char> = g.chars().collect();
    let closes = delimiter_closes(&b);
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        // Extglobs.
        if matches!(c, '?' | '*' | '+' | '@' | '!')
            && b.get(i + 1) == Some(&'(')
            && let Some(close) = close_of(&closes, i + 1)
        {
            let inner: String = b[i + 2..close].iter().collect();
            let alts: Vec<String> = split_top(&inner, '|')
                .iter()
                .map(|a| glob_body(a, approx, depth + 1, work))
                .collect();
            let group = format!("(?:{})", alts.join("|"));
            match c {
                '?' => out.push_str(&format!("{group}?")),
                '*' => out.push_str(&format!("{group}*")),
                '+' => out.push_str(&format!("{group}+")),
                '@' => out.push_str(&group),
                _ => {
                    *approx = true;
                    out.push_str("[^/]*");
                }
            }
            i = close + 1;
            continue;
        }
        match c {
            '*' => {
                if b.get(i + 1) == Some(&'*') {
                    let at_seg_start = i == 0 || b[i - 1] == '/';
                    let mut j = i + 2;
                    while b.get(j) == Some(&'*') {
                        j += 1;
                    }
                    if at_seg_start && b.get(j) == Some(&'/') {
                        out.push_str("(?:.*/)?");
                        i = j + 1;
                    } else if at_seg_start && j == b.len() {
                        out.push_str(".*");
                        i = j;
                    } else {
                        out.push_str("[^/]*");
                        i = j;
                    }
                    continue;
                }
                out.push_str("[^/]*");
            }
            '?' => out.push_str("[^/]"),
            '[' => match close_of(&closes, i) {
                Some(close) if close > i + 1 => {
                    let mut cls: String = b[i + 1..close].iter().collect();
                    if let Some(rest) = cls.strip_prefix('!') {
                        cls = format!("^{rest}");
                    }
                    out.push('[');
                    out.push_str(&cls.replace('\\', "\\\\").replace('[', "\\["));
                    out.push(']');
                    i = close + 1;
                    continue;
                }
                _ => out.push_str("\\["),
            },
            '{' => match close_of(&closes, i) {
                Some(close) => {
                    let inner: String = b[i + 1..close].iter().collect();
                    let parts = split_top(&inner, ',');
                    if parts.len() > 1 {
                        let alts: Vec<String> = parts
                            .iter()
                            .map(|a| glob_body(a, approx, depth + 1, work))
                            .collect();
                        out.push_str(&format!("(?:{})", alts.join("|")));
                    } else {
                        out.push_str(&regex::escape(&format!("{{{inner}}}")));
                    }
                    i = close + 1;
                    continue;
                }
                None => out.push_str("\\{"),
            },
            // A plain group: picomatch keeps parentheses as a regex group, with `|`
            // alternatives (`*.(test|spec).ts`).
            '(' => match close_of(&closes, i) {
                Some(close) => {
                    let inner: String = b[i + 1..close].iter().collect();
                    let alts: Vec<String> = split_top(&inner, '|')
                        .iter()
                        .map(|a| glob_body(a, approx, depth + 1, work))
                        .collect();
                    out.push_str(&format!("(?:{})", alts.join("|")));
                    i = close + 1;
                    continue;
                }
                None => out.push_str("\\("),
            },
            '\\' if i + 1 < b.len() => {
                out.push_str(&regex::escape(&b[i + 1].to_string()));
                i += 2;
                continue;
            }
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    if !charge_glob(work, out.len(), approx) {
        return ".*".to_owned();
    }
    out
}

/// Matching closer for each opener, from one left-to-right pass. `()`, `{}` and
/// `[]` are counted apart, as [`glob_body`] looks up one kind at a time. An
/// opener with no closer is `None` (no second scan of the failed suffix).
fn delimiter_closes(b: &[char]) -> Vec<Option<usize>> {
    let mut close_at = vec![None; b.len()];
    let (mut paren, mut brace, mut bracket) = (Vec::new(), Vec::new(), Vec::new());
    let mut i = 0;
    while i < b.len() {
        if b[i] == '\\' {
            i += 2;
            continue;
        }
        match b[i] {
            '(' => paren.push(i),
            '{' => brace.push(i),
            '[' => bracket.push(i),
            ')' => {
                if let Some(open) = paren.pop() {
                    close_at[open] = Some(i);
                }
            }
            '}' => {
                if let Some(open) = brace.pop() {
                    close_at[open] = Some(i);
                }
            }
            ']' => {
                if let Some(open) = bracket.pop() {
                    close_at[open] = Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    close_at
}

fn close_of(closes: &[Option<usize>], open_at: usize) -> Option<usize> {
    closes.get(open_at).copied().flatten()
}

fn charge_glob(work: &mut usize, n: usize, approx: &mut bool) -> bool {
    *work = work.saturating_add(n);
    if *work > MAX_GLOB_WORK {
        *approx = true;
        false
    } else {
        true
    }
}

/// Splits on `sep` outside `{}`, `()` and `[]`.
fn split_top(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth -= 1,
            _ => {}
        }
        if c == sep && depth == 0 {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

/// Whether the translation of `glob` is exact: it uses only constructs
/// [`glob_to_regex`] implements with picomatch's meaning. Not exact: a negated
/// extglob (approximated), a brace range (`{1..3}`), a POSIX class
/// (`[[:alpha:]]`), an unbalanced bracket, a backslash at the end, a `|`
/// outside a group (picomatch passes it to its regex, where `**/*.test.ts|**/*.
/// spec.ts` matches `a.test.ts`; the translator takes it literally). An adapter
/// may only conclude "this pattern matches no file" from an exact one.
pub fn glob_is_exact(glob: &str) -> bool {
    let (re, approx) = glob_to_regex(glob);
    if approx
        || Regex::new(&re).is_err()
        || glob.contains("[[:")
        || glob.ends_with('\\')
        || split_top(glob, '|').len() > 1
    {
        return false;
    }
    let b: Vec<char> = glob.chars().collect();
    let closes = delimiter_closes(&b);
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            '\\' => i += 1,
            '{' => match close_of(&closes, i) {
                Some(close) => {
                    let inner: String = b[i + 1..close].iter().collect();
                    if inner.contains("..") {
                        return false;
                    }
                }
                None => return false,
            },
            '(' if close_of(&closes, i).is_none() => return false,
            '[' if close_of(&closes, i).is_none() => return false,
            _ => {}
        }
        i += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob_matches(glob: &str, path: &str) -> bool {
        Regex::new(&glob_to_regex(glob).0).is_ok_and(|r| r.is_match(path))
    }

    /// An unmatched group is a literal parenthesis, found in one pass. A
    /// pattern over the length budget is "anything", not a translation of
    /// the suffix.
    #[test]
    fn unmatched_groups_and_length_budget() {
        assert!(glob_matches("app/(auth/*.ts", "app/(auth/a.ts"));
        assert!(!glob_matches("app/(auth/*.ts", "app/auth/a.ts"));
        assert!(!glob_is_exact("app/(auth/*.ts"));
        assert!(glob_matches("a{b.ts", "a{b.ts"));
        let long = "a".repeat(MAX_GLOB_CHARS + 8);
        let (re, approx) = glob_to_regex(&long);
        assert!(approx);
        assert_eq!(re, "^.*$");
        assert!(!glob_is_exact(&long));
    }

    #[test]
    fn shared_glob_syntax_is_compiled_to_an_anchored_regex() {
        assert!(glob_matches("src/*.ts", "src/a.ts"));
        assert!(!glob_matches("src/*.ts", "src/a/b.ts"));
        assert!(glob_matches(
            "**/*.{test,spec}.?(c|m)[jt]s?(x)",
            "a/b.test.ts"
        ));
        assert!(glob_matches("packages/@(a|b)", "packages/a"));
        let (_, approx) = glob_to_regex("**/!(x).ts");
        assert!(approx);
    }
}
