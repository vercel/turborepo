//! A small path glob matcher: `*`, `?`, `[abc]`, `[!a-z]`, `{a,b}` and `**`
//! segments. Shared by the graph query language and the file-system access log
//! ([`crate::fsx`]).
//!
//! `*`, `?` and classes never match `/`. `**` as a whole segment matches zero
//! or more segments (`a/**/b` matches `a/b` and `a/x/y/b`; `a/**` matches
//! everything below `a`). Braces are expanded at compile time and may nest, but
//! only within a budget: groups multiply, and a checkout's own configuration
//! must not be able to make the expansion exhaust memory. A backslash takes the
//! next character literally, everywhere (`\[id\]` is the name `[id]`,
//! `\{a,b\}` the name `{a,b}`).

/// Whether `s` contains glob metacharacters.
pub fn is_glob(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'[' | b'{'))
}

/// The characters [`escape`] puts a backslash before: the ones that start glob
/// syntax ([`is_glob`]) and the backslash itself.
const SPECIAL: [char; 5] = ['*', '?', '[', '{', '\\'];

/// The pattern that matches exactly the name `name` and nothing else: the name
/// with a backslash before each character that has a meaning in a pattern. A
/// name without such a character is its own pattern.
///
/// A directory called `[id]` (a route segment of Next.js) or `{slug}` is a name
/// like any other, and the record of a lookup that asked for it by name has to
/// say that name: read as a pattern, `[id]` matches `i` and `d`.
pub fn escape(name: &str) -> String {
    if !name.contains(SPECIAL) {
        return name.to_owned();
    }
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if SPECIAL.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The one name that `pattern` matches when no glob syntax is left once its
/// escapes are read (the inverse of [`escape`]); `None` for a pattern with a
/// wildcard, a class or braces, and for one that ends in a lone backslash.
pub fn literal(pattern: &str) -> Option<String> {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            '*' | '?' | '[' | '{' => return None,
            c => out.push(c),
        }
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Lit(Box<[u8]>),
    Any,
    Star,
    /// `**/`: empty, or any string ending in `/`.
    DirStar,
    /// Trailing `**`: anything.
    AnyAll,
    Class {
        negated: bool,
        ranges: Box<[(u8, u8)]>,
    },
}

/// A compiled glob.
#[derive(Clone, Debug)]
pub struct Glob {
    source: String,
    alts: Vec<Vec<Tok>>,
}

/// The most alternatives one pattern's braces may expand to.
const MAX_ALTERNATIVES: usize = 1024;

/// The most bytes the alternatives of one pattern together may take.
const MAX_EXPANDED_BYTES: usize = 1 << 20;

/// The most brace groups one path of the expansion may open.
const MAX_BRACE_DEPTH: usize = 32;

/// A glob syntax error.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message} at byte {offset}")]
pub struct GlobError {
    /// Byte offset into the pattern.
    pub offset: usize,
    /// What is wrong.
    pub message: String,
}

impl Glob {
    /// Compiles `pattern`.
    pub fn new(pattern: &str) -> Result<Glob, GlobError> {
        let expanded = expand_braces(pattern)?;
        let alts = expanded
            .iter()
            .map(|p| compile(p))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Glob {
            source: pattern.to_owned(),
            alts,
        })
    }

    /// The source pattern.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether `path` matches.
    pub fn matches(&self, path: &str) -> bool {
        let s = path.as_bytes();
        self.alts.iter().any(|t| match_toks(t, s))
    }

    /// The literal prefix of each alternative: every match starts with one of
    /// these.
    pub fn literal_prefixes(&self) -> Vec<&[u8]> {
        self.alts
            .iter()
            .map(|t| match t.first() {
                Some(Tok::Lit(l)) => &l[..],
                _ => &[][..],
            })
            .collect()
    }
}

struct Budget {
    alternatives: usize,
    bytes: usize,
}

impl Budget {
    fn charge(&mut self, len: usize) -> Result<(), GlobError> {
        let Some(bytes) = self.bytes.checked_sub(len) else {
            return Err(GlobError {
                offset: 0,
                message: format!("more than {MAX_EXPANDED_BYTES} bytes of brace alternatives"),
            });
        };
        let Some(alternatives) = self.alternatives.checked_sub(1) else {
            return Err(GlobError {
                offset: 0,
                message: format!("more than {MAX_ALTERNATIVES} brace alternatives"),
            });
        };
        self.bytes = bytes;
        self.alternatives = alternatives;
        Ok(())
    }
}

fn expand_braces(p: &str) -> Result<Vec<String>, GlobError> {
    let mut budget = Budget {
        alternatives: MAX_ALTERNATIVES,
        bytes: MAX_EXPANDED_BYTES,
    };
    let mut out = Vec::new();
    expand_into(p, 0, &mut budget, &mut out)?;
    Ok(out)
}

fn expand_into(
    p: &str,
    depth: usize,
    budget: &mut Budget,
    out: &mut Vec<String>,
) -> Result<(), GlobError> {
    let b = p.as_bytes();
    // Find the first top-level `{` and its matching `}`.
    let mut i = 0;
    let mut in_class = false;
    while i < b.len() {
        match b[i] {
            // An escaped character opens and closes nothing.
            b'\\' => i += 1,
            b'[' if !in_class => in_class = true,
            b']' if in_class => in_class = false,
            b'{' if !in_class => {
                if depth >= MAX_BRACE_DEPTH {
                    return Err(GlobError {
                        offset: i,
                        message: format!("more than {MAX_BRACE_DEPTH} brace groups"),
                    });
                }
                let mut nest = 0;
                let mut parts = Vec::new();
                let mut start = i + 1;
                let mut j = i;
                while j < b.len() {
                    match b[j] {
                        b'\\' => j += 1,
                        b'{' => nest += 1,
                        b'}' => {
                            nest -= 1;
                            if nest == 0 {
                                parts.push(&p[start..j]);
                                break;
                            }
                        }
                        b',' if nest == 1 => {
                            parts.push(&p[start..j]);
                            start = j + 1;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if j >= b.len() {
                    return Err(GlobError {
                        offset: i,
                        message: "unclosed '{'".into(),
                    });
                }
                let (head, tail) = (&p[..i], &p[j + 1..]);
                for part in parts {
                    expand_into(&format!("{head}{part}{tail}"), depth + 1, budget, out)?;
                }
                return Ok(());
            }
            _ => {}
        }
        i += 1;
    }
    budget.charge(p.len())?;
    out.push(p.to_owned());
    Ok(())
}

fn compile(p: &str) -> Result<Vec<Tok>, GlobError> {
    let b = p.as_bytes();
    let mut toks = Vec::new();
    let mut lit = Vec::new();
    let flush = |lit: &mut Vec<u8>, toks: &mut Vec<Tok>| {
        if !lit.is_empty() {
            toks.push(Tok::Lit(std::mem::take(lit).into()));
        }
    };
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'*' => {
                flush(&mut lit, &mut toks);
                let double = b.get(i + 1) == Some(&b'*');
                let seg_start = i == 0 || b[i - 1] == b'/';
                if double && seg_start {
                    match b.get(i + 2) {
                        Some(b'/') => {
                            toks.push(Tok::DirStar);
                            i += 3;
                            continue;
                        }
                        None => {
                            toks.push(Tok::AnyAll);
                            i += 2;
                            continue;
                        }
                        _ => {}
                    }
                }
                if toks.last() != Some(&Tok::Star) {
                    toks.push(Tok::Star);
                }
                i += if double { 2 } else { 1 };
            }
            b'?' => {
                flush(&mut lit, &mut toks);
                toks.push(Tok::Any);
                i += 1;
            }
            b'[' => {
                flush(&mut lit, &mut toks);
                let start = i;
                i += 1;
                let negated = matches!(b.get(i), Some(b'!' | b'^'));
                if negated {
                    i += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                loop {
                    let Some(&c) = b.get(i) else {
                        return Err(GlobError {
                            offset: start,
                            message: "unclosed '['".into(),
                        });
                    };
                    if c == b']' && !first {
                        i += 1;
                        break;
                    }
                    first = false;
                    if b.get(i + 1) == Some(&b'-') && b.get(i + 2).is_some_and(|&e| e != b']') {
                        ranges.push((c, b[i + 2]));
                        i += 3;
                    } else {
                        ranges.push((c, c));
                        i += 1;
                    }
                }
                toks.push(Tok::Class {
                    negated,
                    ranges: ranges.into(),
                });
            }
            b'\\' if i + 1 < b.len() => {
                lit.push(b[i + 1]);
                i += 2;
            }
            c => {
                lit.push(c);
                i += 1;
            }
        }
    }
    flush(&mut lit, &mut toks);
    Ok(toks)
}

fn match_toks(t: &[Tok], s: &[u8]) -> bool {
    let n = s.len();
    let mut rows = vec![false; 2 * (n + 1)];
    // `rest[j]`: the tokens after the current one match `s[j..]`. The two rows
    // trade places at the end of every token.
    let (mut rest, mut row) = rows.split_at_mut(n + 1);
    rest[0] = true;
    for tok in t {
        row.fill(false);
        match tok {
            Tok::Lit(l) => {
                for j in 0..=n {
                    if rest[j] && s[j..].starts_with(l) {
                        row[j + l.len()] = true;
                    }
                }
            }
            Tok::Any => {
                for j in 1..=n {
                    row[j] = s[j - 1] != b'/' && rest[j - 1];
                }
            }
            Tok::Class { negated, ranges } => {
                for j in 1..=n {
                    let c = s[j - 1];
                    row[j] = c != b'/'
                        && ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi) != *negated
                        && rest[j - 1];
                }
            }
            Tok::Star => {
                row[0] = rest[0];
                for j in 1..=n {
                    row[j] = rest[j] || (s[j - 1] != b'/' && row[j - 1]);
                }
            }
            Tok::DirStar => {
                let mut behind = false;
                for j in 0..=n {
                    row[j] = rest[j] || (j > 0 && s[j - 1] == b'/' && behind);
                    behind |= rest[j];
                }
            }
            Tok::AnyAll => {
                let mut behind = false;
                for j in 0..=n {
                    row[j] = rest[j] || behind;
                    behind |= rest[j];
                }
            }
        }
        std::mem::swap(&mut row, &mut rest);
    }
    rest[n]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, s: &str) -> bool {
        Glob::new(p).unwrap().matches(s)
    }

    #[test]
    fn basics() {
        assert!(m("src/*.ts", "src/a.ts"));
        assert!(!m("src/*.ts", "src/x/a.ts"));
        assert!(m("src/**/*.ts", "src/a.ts"));
        assert!(m("src/**/*.ts", "src/x/y/a.ts"));
        assert!(!m("src/**/*.ts", "lib/a.ts"));
        assert!(m("**", "a/b/c"));
        assert!(m("**/*.json", "a.json"));
        assert!(m("a/**", "a/b/c"));
        assert!(!m("a/**", "ab/c"));
        assert!(m("?.js", "a.js"));
        assert!(!m("?.js", "/.js"));
        assert!(m("[a-c].js", "b.js"));
        assert!(!m("[!a-c].js", "b.js"));
        assert!(m("*.{js,ts}", "x.ts"));
        assert!(m("{a,b/{c,d}}/x", "b/d/x"));
        assert!(!m("*.{js,ts}", "x.md"));
        assert!(m("a\\*b", "a*b"));
        assert!(m("*", "abc"));
        assert!(!m("*", "a/b"));
    }

    #[test]
    fn an_escaped_bracket_or_brace_is_a_character() {
        assert!(m(r"\[id\]", "[id]"));
        assert!(!m(r"\[id\]", "i"));
        assert!(m(r"\{a,b\}", "{a,b}"));
        assert!(!m(r"\{a,b\}", "a"));
        assert!(m(r"\{x\}/*.{js,ts}", "{x}/a.ts"));
        assert!(m(r"{a\,b,c}", "a,b"));
        assert!(m(r"{\{,x}y", "{y"));
        assert!(m(r"{\{,x}y", "xy"));
        assert!(Glob::new(r"a\{b}").is_ok());
        assert!(Glob::new(r"a{b\}").is_err());
    }

    #[test]
    fn a_name_as_a_pattern() {
        for name in [
            "base",
            "[id]",
            "[...slug]",
            "[[...all]]",
            "{a,b}",
            "a*b",
            "what?",
            r"back\slash",
            "a]b",
            "a}b",
            "!x",
            "(group)",
            "@modal",
            "a,b",
            r"\",
        ] {
            let p = escape(name);
            assert_eq!(literal(&p).as_deref(), Some(name), "{p}");
            assert!(m(&p, name), "{p}");
            assert_eq!(is_glob(name) || name.contains('\\'), p != name, "{p}");
        }
        // The pattern of `[id]` matches that name alone.
        assert_eq!(escape("[id]"), r"\[id]");
        for other in ["i", "d", "id", "[id", "x[id]", r"\[id]"] {
            assert!(!m(&escape("[id]"), other), "{other}");
        }
        for p in ["*", "a*", "[id]", "{a,b}", "x?", r"a\"] {
            assert_eq!(literal(p), None, "{p}");
        }
        assert_eq!(literal("plain.json").as_deref(), Some("plain.json"));
    }

    #[test]
    fn several_stars_and_a_name_that_fails_at_the_end() {
        // Twenty stars against a name that never takes the `b`: a backtracking
        // matcher retries an exponential number of splits here and does not
        // finish, so this test is the guard against one coming back.
        let stars = 20;
        let pattern = format!("{}b", "*a".repeat(stars));
        let name = "a".repeat(2 * stars);
        assert!(!m(&pattern, &name));
        assert!(m(&pattern, &format!("{name}b")));
        assert!(m(&format!("{}*", "*a".repeat(stars)), &name));
    }

    #[test]
    fn within_the_budget_braces_still_expand_and_match() {
        assert!(m("{a,b}{c,d}{e,f}", "ace"));
        assert!(m("{a,b}{c,d}{e,f}", "bdf"));
        assert!(!m("{a,b}{c,d}{e,f}", "abd"));
        let widest = "{a,b}".repeat(10);
        assert_eq!(Glob::new(&widest).unwrap().alts.len(), MAX_ALTERNATIVES);
        assert!(m(&widest, &"a".repeat(10)));
        assert!(Glob::new(&"{a,b}".repeat(11)).is_err());
    }

    #[test]
    fn a_pattern_too_big_to_expand_is_refused() {
        let adjacent = "{a,b}".repeat(200);
        let nested = format!("{}x{}", "{a,".repeat(200), "}".repeat(200));
        let single_part = format!("{}x", "{a}".repeat(200));
        let long = format!("{}{}", "{a,b}".repeat(10), "x".repeat(1020));
        for pattern in [&adjacent, &nested, &single_part, &long] {
            let err = Glob::new(pattern).unwrap_err();
            assert!(err.message.contains("brace"), "{pattern}: {err}");
        }
    }

    #[test]
    fn prefixes_and_errors() {
        let g = Glob::new("src/{a,b}/*.ts").unwrap();
        assert_eq!(g.literal_prefixes(), vec![&b"src/a/"[..], &b"src/b/"[..]]);
        assert_eq!(
            Glob::new("**/x").unwrap().literal_prefixes(),
            vec![&b""[..]]
        );
        assert!(Glob::new("a{b").is_err());
        assert!(Glob::new("a[b").is_err());
        assert!(is_glob("a/*") && !is_glob("a/b.ts"));
    }
}
