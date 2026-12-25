//! Path globs.
//!
//! One syntax for every glob in the trace engine:
//!
//! - `*` matches any run of bytes except `/`;
//! - `**` matches any run of bytes, including `/`;
//! - `**/` matches the empty string or any run ending in `/`, so `a/**/b`
//!   matches `a/b` and `a/x/y/b`;
//! - `?` matches one byte except `/`;
//! - `[abc]`, `[a-z]` and `[!a-z]` (or `[^a-z]`) match one byte except `/` in
//!   the class;
//! - `{a,b}` alternatives, nested;
//! - a backslash makes the next byte literal, everywhere (`\[id\]` is the name
//!   `[id]`, `\{a,b\}` the name `{a,b}`).
//!
//! Patterns match the whole path, and a leading `./` in a pattern or a path is
//! ignored. Matching is a table over (pattern token, path byte), so it runs in
//! polynomial time for any pattern: no exponential backtracking. Literal
//! prefixes and exact necessary conditions for plain alternatives reject paths
//! before the table runs.
//!
//! Braces are expanded when a pattern is compiled, within fixed budgets: groups
//! multiply, and a checkout's own configuration must not be able to make the
//! expansion exhaust memory or work. [`Glob::new`] refuses a malformed pattern
//! or one over the braces budget with [`GlobError`]. [`Glob::new_lenient`] and
//! the free matching functions [`matches`], [`matches_bounded`] and
//! [`expand_braces`] keep untrusted config patterns working: an unclosed `{`
//! or `[` is literal, and a brace expansion over budget becomes
//! [`brace_cover`] (or [`matches_bounded`] answers `None`).
//!
//! [`GlobSet`] keeps the `--ignore` matching rule: a pattern without `/`
//! matches the file name, and a pattern with `/` matches the whole path
//! relative to the trace base.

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

/// The most alternatives one pattern may expand to before the rest is covered
/// rather than dropped.
const MAX_ALTERNATIVES: usize = 1_024;

/// Brace groups opened while expanding one pattern.
const MAX_BRACE_GROUPS: usize = 4_096;

/// Bytes of intermediate and result strings one expansion may allocate.
const MAX_BRACE_BYTES: usize = 1 << 20;

/// Group scans and expansions one pattern may perform.
const MAX_BRACE_WORK: usize = 100_000;

/// Brace groups one path of the expansion may open.
const MAX_BRACE_DEPTH: usize = 32;

/// Brace expansion that stopped because a budget was spent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BraceExpand {
    /// Alternatives, in the same order as a full expansion. Empty when
    /// [`truncated`](Self::truncated) is set before any alternative was kept:
    /// callers that need coverage use [`brace_cover`], not a partial list.
    pub alts: Vec<String>,
    /// A budget was spent. The alternatives are not the whole expansion.
    pub truncated: bool,
}

struct BraceBudget {
    groups: usize,
    bytes: usize,
    work: usize,
    excess: Option<String>,
}

impl BraceBudget {
    fn new() -> Self {
        Self {
            groups: MAX_BRACE_GROUPS,
            bytes: MAX_BRACE_BYTES,
            work: MAX_BRACE_WORK,
            excess: None,
        }
    }

    fn take(&mut self, kind: BudgetKind, n: usize) -> bool {
        if self.excess.is_some() {
            return false;
        }
        let slot = match kind {
            BudgetKind::Groups => &mut self.groups,
            BudgetKind::Bytes => &mut self.bytes,
            BudgetKind::Work => &mut self.work,
        };
        if *slot < n {
            *slot = 0;
            self.excess = Some(match kind {
                BudgetKind::Groups => format!("more than {MAX_BRACE_GROUPS} brace groups"),
                BudgetKind::Bytes => {
                    format!("more than {MAX_BRACE_BYTES} bytes of brace alternatives")
                }
                BudgetKind::Work => format!("more than {MAX_BRACE_WORK} brace expansion steps"),
            });
            false
        } else {
            *slot -= n;
            true
        }
    }

    fn set(&mut self, message: String) {
        if self.excess.is_none() {
            self.excess = Some(message);
        }
    }

    fn over(&mut self, fallback: &str) -> BraceOutcome {
        BraceOutcome::OverBudget(self.excess.take().unwrap_or_else(|| fallback.to_owned()))
    }
}

enum BudgetKind {
    Groups,
    Bytes,
    Work,
}

enum FoundGroup {
    /// No `{` outside an escape or a character class.
    None,
    /// A `{` with no matching `}`. The pattern is left unexpanded.
    Unclosed { open: usize },
    Group {
        open: usize,
        close: usize,
        commas: Vec<usize>,
    },
}

/// The outcome of one brace expansion pass.
enum BraceOutcome {
    Complete(Vec<String>),
    Unclosed { open: usize },
    OverBudget(String),
}

/// Expands `{a,b}` alternatives.
///
/// A backslash escapes the next byte, so `\{` and `\,` stay literal. A comma or
/// brace inside a character class is not brace syntax. An unclosed `{` is left
/// unexpanded. The expansion is iterative. Budgets are checked before a group
/// is opened and before an intermediate string is allocated. Past a budget the
/// result is [`brace_cover`], not a partial list: a partial list drops
/// alternatives.
pub fn expand_braces(p: &str) -> Vec<String> {
    let exp = expand_braces_limited(p);
    if exp.truncated {
        vec![brace_cover(p)]
    } else {
        exp.alts
    }
}

/// [`expand_braces`] with the truncation flag kept.
pub fn expand_braces_limited(p: &str) -> BraceExpand {
    match expand_braces_inner(p) {
        BraceOutcome::Complete(alts) => BraceExpand {
            alts,
            truncated: false,
        },
        BraceOutcome::Unclosed { .. } => BraceExpand {
            alts: vec![p.to_string()],
            truncated: false,
        },
        BraceOutcome::OverBudget(_) => BraceExpand {
            alts: Vec::new(),
            truncated: true,
        },
    }
}

fn expand_braces_inner(p: &str) -> BraceOutcome {
    let mut budget = BraceBudget::new();
    // The input itself is one copy, as the unexpanded result was. Further
    // alternatives have to fit in the byte budget before they are allocated.
    if p.len() > budget.bytes {
        budget.bytes = 0;
        if p.contains('{') {
            budget.set(format!(
                "more than {MAX_BRACE_BYTES} bytes of brace alternatives"
            ));
        }
    } else {
        budget.bytes -= p.len();
    }
    let mut pending = vec![(p.to_string(), 0usize)];
    let mut out = Vec::new();
    while let Some((cur, depth)) = pending.pop() {
        if budget.excess.is_some() {
            return budget.over("brace expansion exceeded its budget");
        }
        if !budget.take(BudgetKind::Work, 1) {
            return budget.over("brace expansion exceeded its work budget");
        }
        match find_group(&cur) {
            FoundGroup::None => {
                if out.len() >= MAX_ALTERNATIVES {
                    return BraceOutcome::OverBudget(format!(
                        "more than {MAX_ALTERNATIVES} brace alternatives"
                    ));
                }
                out.push(cur);
            }
            FoundGroup::Unclosed { open } => return BraceOutcome::Unclosed { open },
            FoundGroup::Group {
                open,
                close,
                commas,
            } => {
                if depth >= MAX_BRACE_DEPTH {
                    return BraceOutcome::OverBudget(format!(
                        "more than {MAX_BRACE_DEPTH} brace groups"
                    ));
                }
                if !budget.take(BudgetKind::Groups, 1) || !budget.take(BudgetKind::Work, 1) {
                    return budget.over("brace expansion exceeded its work budget");
                }
                let mut built = Vec::new();
                let mut start = open + 1;
                for end in commas.into_iter().chain([close]) {
                    let next_len = open + (end - start) + (cur.len() - close - 1);
                    if !budget.take(BudgetKind::Work, 1)
                        || !budget.take(BudgetKind::Bytes, next_len)
                    {
                        return budget.over("brace expansion exceeded its bytes budget");
                    }
                    let mut next = String::with_capacity(next_len);
                    next.push_str(&cur[..open]);
                    next.push_str(&cur[start..end]);
                    next.push_str(&cur[close + 1..]);
                    built.push(next);
                    start = end + 1;
                }
                for next in built.into_iter().rev() {
                    pending.push((next, depth + 1));
                }
            }
        }
    }
    BraceOutcome::Complete(out)
}

/// A pattern that matches every alternative of `p`, and possibly more.
///
/// A brace group whose alternatives stay in one path segment becomes `*`. A
/// group that can cross `/` (including `**`) needs a recursive cover. An
/// escaped brace is not a group.
pub fn brace_cover(p: &str) -> String {
    if p.len() > MAX_BRACE_BYTES || p.bytes().filter(|&c| c == b'{').count() > MAX_BRACE_GROUPS {
        return "**".to_string();
    }
    let b = p.as_bytes();
    let mut out = String::with_capacity(p.len());
    let mut i = 0;
    let mut in_class = false;
    while i < b.len() {
        match b[i] {
            b'\\' => {
                let end = (i + 2).min(b.len());
                out.push_str(&p[i..end]);
                i = end;
            }
            b'[' if !in_class => {
                in_class = true;
                out.push('[');
                i += 1;
            }
            b']' if in_class => {
                in_class = false;
                out.push(']');
                i += 1;
            }
            b'{' if !in_class => {
                let mut depth = 0;
                let mut class = false;
                let mut j = i;
                let mut recursive = false;
                let mut closed = false;
                while j < b.len() {
                    match b[j] {
                        b'\\' => j += 1,
                        b'[' if !class => class = true,
                        b']' if class => class = false,
                        b'{' if !class => depth += 1,
                        b'}' if !class => {
                            depth -= 1;
                            if depth == 0 {
                                closed = true;
                                j += 1;
                                break;
                            }
                        }
                        b'/' | b'*' if !class => recursive = true,
                        _ => {}
                    }
                    j += 1;
                }
                if !closed {
                    return "**".to_string();
                }
                out.push_str(if recursive { "**" } else { "*" });
                i = j;
            }
            _ => {
                let ch = p[i..].chars().next().unwrap_or('\u{FFFD}');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// The first `{...}` outside an escape or a character class.
fn find_group(p: &str) -> FoundGroup {
    let b = p.as_bytes();
    let mut i = 0;
    let mut in_class = false;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' if !in_class => {
                in_class = true;
                i += 1;
            }
            b']' if in_class => {
                in_class = false;
                i += 1;
            }
            b'{' if !in_class => {
                let open = i;
                let mut depth = 0;
                let mut class = false;
                let mut commas = Vec::new();
                let mut j = i;
                let mut closed = None;
                while j < b.len() {
                    match b[j] {
                        b'\\' => j += 1,
                        b'[' if !class => class = true,
                        b']' if class => class = false,
                        b'{' if !class => depth += 1,
                        b'}' if !class => {
                            depth -= 1;
                            if depth == 0 {
                                closed = Some(j);
                                break;
                            }
                        }
                        b',' if !class && depth == 1 => commas.push(j),
                        _ => {}
                    }
                    j += 1;
                }
                return match closed {
                    Some(close) => FoundGroup::Group {
                        open,
                        close,
                        commas,
                    },
                    None => FoundGroup::Unclosed { open },
                };
            }
            _ => i += 1,
        }
    }
    FoundGroup::None
}

/// A glob syntax error.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message} at byte {offset}")]
pub struct GlobError {
    /// Byte offset into the pattern.
    pub offset: usize,
    /// What is wrong.
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Byte(u8),
    Any,
    Star,
    DoubleStar,
    DirsSlash,
    Class(Vec<(u8, u8)>, bool),
}

/// A compiled glob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Glob {
    source: String,
    alts: Vec<Alt>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Alt {
    toks: Vec<Tok>,
    nfa: Vec<NState>,
    prefix: Box<[u8]>,
    prefilter: Prefilter,
}

impl Glob {
    /// Compiles `pattern`, refusing a malformed pattern (`unclosed '{'`,
    /// `unclosed '['`) or one over the brace expansion budgets.
    pub fn new(pattern: &str) -> Result<Glob, GlobError> {
        Self::compile(pattern, true)
    }

    /// Compiles `pattern` without refusing an untrusted pattern: an unclosed
    /// `{` or `[` is literal and a brace expansion over budget becomes
    /// [`brace_cover`]. Never fails.
    pub fn new_lenient(pattern: &str) -> Glob {
        match Self::compile(pattern, false) {
            Ok(g) => g,
            Err(_) => Glob {
                source: pattern.to_owned(),
                alts: Vec::new(),
            },
        }
    }

    fn compile(pattern: &str, strict: bool) -> Result<Glob, GlobError> {
        let texts: Vec<String> = match expand_braces_inner(pattern) {
            BraceOutcome::Complete(alts) => alts,
            BraceOutcome::Unclosed { open } if strict => {
                return Err(GlobError {
                    offset: open,
                    message: "unclosed '{'".into(),
                });
            }
            BraceOutcome::Unclosed { .. } => vec![pattern.to_owned()],
            BraceOutcome::OverBudget(message) if strict => {
                return Err(GlobError { offset: 0, message });
            }
            BraceOutcome::OverBudget(_) => vec![brace_cover(pattern)],
        };
        let mut alts = Vec::with_capacity(texts.len());
        for text in texts {
            let pat = text.strip_prefix("./").unwrap_or(&text);
            let toks = compile_tokens(pat, strict)?;
            let prefix = literal_prefix(&toks);
            let nfa = nfa_from_toks(&toks);
            let prefilter = Prefilter::new(pat);
            alts.push(Alt {
                toks,
                nfa,
                prefix,
                prefilter,
            });
        }
        Ok(Glob {
            source: pattern.to_owned(),
            alts,
        })
    }

    /// The pattern as written.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether `path` matches.
    pub fn matches(&self, path: &str) -> bool {
        self.matches_bytes(path.as_bytes())
    }

    /// Whether `path` (raw bytes) matches.
    pub fn matches_bytes(&self, path: &[u8]) -> bool {
        let p = path.strip_prefix(b"./").unwrap_or(path);
        self.alts
            .iter()
            .any(|alt| alt.prefilter.matches(p) && match_one(&alt.toks, p))
    }

    /// The literal prefix of each alternative: every match starts with one of
    /// these.
    pub fn literal_prefixes(&self) -> Vec<&[u8]> {
        self.alts.iter().map(|alt| &alt.prefix[..]).collect()
    }

    /// The full glob automaton's state after `rel`, encoded as words of bits.
    /// Two paths with equal states match the same descendants.
    pub fn prefix_state(&self, rel: &str) -> Vec<u64> {
        self.eval(rel).1
    }

    /// How many leading segments of the pattern can be matched by `rel` as a
    /// prefix of some descendant path (higher is more specific); `None` when
    /// `rel` is incompatible with the pattern's anchored prefix.
    pub fn prefix_rank(&self, rel: &str) -> Option<usize> {
        self.eval(rel).0
    }

    /// The prefix rank and automaton state of `rel` (see [`Self::prefix_rank`]
    /// and [`Self::prefix_state`]).
    pub fn eval(&self, rel: &str) -> (Option<usize>, Vec<u64>) {
        let path = rel.strip_prefix("./").unwrap_or(rel);
        let mut rank = None;
        let mut state = Vec::new();
        for alt in &self.alts {
            let states = token_states(&alt.nfa, path.as_bytes());
            if let Some(r) = states.iter().rposition(|&x| x) {
                rank = Some(rank.map_or(r, |cur: usize| cur.max(r)));
            }
            let mut words = vec![0u64; states.len().div_ceil(64)];
            for (i, &s) in states.iter().enumerate() {
                if s {
                    words[i / 64] |= 1u64 << (i % 64);
                }
            }
            state.extend(words);
        }
        (rank, state)
    }
}

/// Whether `path` (relative, `/`-separated) matches `pattern` (the lenient
/// [`Glob::new_lenient`] semantics: an untrusted pattern never fails).
pub fn matches(pattern: &str, path: &str) -> bool {
    let path = path.strip_prefix("./").unwrap_or(path);
    expand_braces(pattern)
        .iter()
        .any(|p| match_one(&compile_lenient(p), path.as_bytes()))
}

/// [`matches`] that distinguishes a pattern whose braces could not be expanded
/// within [`expand_braces_limited`]'s budgets (`None`) from a definite answer.
///
/// A caller that excludes on `Some(true)` must not treat `None` as a match:
/// dropping the exclude keeps the file, which is the conservative side.
pub fn matches_bounded(pattern: &str, path: &str) -> Option<bool> {
    let path = path.strip_prefix("./").unwrap_or(path);
    let exp = expand_braces_limited(pattern);
    if exp.truncated {
        return None;
    }
    Some(
        exp.alts
            .iter()
            .any(|p| match_one(&compile_lenient(p), path.as_bytes())),
    )
}

/// The longest leading run of `pattern`'s `/`-segments without glob syntax
/// (`src/a/**/*.ts` → `src/a`), and the rest.
pub fn split_static_prefix(pattern: &str) -> (&str, &str) {
    let p = pattern.strip_prefix("./").unwrap_or(pattern);
    let mut end = 0;
    for (i, seg) in p.split('/').enumerate() {
        if is_glob(seg) {
            break;
        }
        let seg_end = if i == 0 {
            seg.len()
        } else {
            end + 1 + seg.len()
        };
        if seg_end >= p.len() {
            // The whole pattern is literal.
            return (p, "");
        }
        end = seg_end;
    }
    if end == 0 {
        ("", p)
    } else {
        (&p[..end], &p[end + 1..])
    }
}

/// How many leading segments of `pattern` can be matched by `rel` as a prefix
/// of some descendant path (higher is more specific). `None` when `rel` is
/// incompatible with the pattern's anchored prefix.
///
/// Compatibility is decided by the glob's full byte-level automaton
/// ([`Glob`]), so `**` crossing directory boundaries matches with the same
/// semantics as [`matches`].
pub fn prefix_rank(pattern: &str, rel: &str) -> Option<usize> {
    Glob::new_lenient(pattern).prefix_rank(rel)
}

/// The full glob automaton's state after `rel`, encoded as words of bits.
/// Two paths with equal states match the same descendants.
pub fn prefix_state(pattern: &str, rel: &str) -> Vec<u64> {
    Glob::new_lenient(pattern).prefix_state(rel)
}

fn compile_lenient(p: &str) -> Vec<Tok> {
    compile_tokens(p, false).unwrap_or_default()
}

fn compile_tokens(p: &str, strict: bool) -> Result<Vec<Tok>, GlobError> {
    let p = p.strip_prefix("./").unwrap_or(p);
    let b = p.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'*' if b.get(i + 1) == Some(&b'*') => {
                if b.get(i + 2) == Some(&b'/') {
                    toks.push(Tok::DirsSlash);
                    i += 3;
                } else {
                    toks.push(Tok::DoubleStar);
                    i += 2;
                }
            }
            b'*' => {
                toks.push(Tok::Star);
                i += 1;
            }
            b'?' => {
                toks.push(Tok::Any);
                i += 1;
            }
            b'[' => {
                let start = i;
                let mut j = i + 1;
                let neg = matches!(b.get(j), Some(b'!' | b'^'));
                if neg {
                    j += 1;
                }
                let body_start = j;
                while j < b.len() && (b[j] != b']' || j == body_start) {
                    j += 1;
                }
                if j >= b.len() {
                    if strict {
                        return Err(GlobError {
                            offset: start,
                            message: "unclosed '['".into(),
                        });
                    }
                    toks.push(Tok::Byte(b'['));
                    i += 1;
                    continue;
                }
                let body = &b[body_start..j];
                let mut ranges = Vec::new();
                let mut k = 0;
                while k < body.len() {
                    if k + 2 < body.len() && body[k + 1] == b'-' {
                        ranges.push((body[k], body[k + 2]));
                        k += 3;
                    } else {
                        ranges.push((body[k], body[k]));
                        k += 1;
                    }
                }
                toks.push(Tok::Class(ranges, neg));
                i = j + 1;
            }
            b'\\' if i + 1 < b.len() => {
                toks.push(Tok::Byte(b[i + 1]));
                i += 2;
            }
            c => {
                toks.push(Tok::Byte(c));
                i += 1;
            }
        }
    }
    Ok(toks)
}

fn literal_prefix(toks: &[Tok]) -> Box<[u8]> {
    let mut out = Vec::new();
    for tok in toks {
        match tok {
            Tok::Byte(c) => out.push(*c),
            _ => break,
        }
    }
    out.into_boxed_slice()
}

fn match_one(toks: &[Tok], s: &[u8]) -> bool {
    // dp[j]: tokens[..i] match s[..j].
    let mut dp = vec![false; s.len() + 1];
    dp[0] = true;
    for t in toks {
        let mut next = vec![false; s.len() + 1];
        match t {
            Tok::Star | Tok::DoubleStar => {
                let cross = matches!(t, Tok::DoubleStar);
                for j in 0..=s.len() {
                    if dp[j] || (j > 0 && next[j - 1] && (cross || s[j - 1] != b'/')) {
                        next[j] = true;
                    }
                }
            }
            Tok::DirsSlash => {
                // Empty, or any run ending in '/'.
                let mut reach = false;
                for j in 0..=s.len() {
                    if dp[j] {
                        next[j] = true;
                        reach = true;
                    }
                    if reach && j < s.len() && s[j] == b'/' {
                        next[j + 1] = true;
                    }
                }
            }
            _ => {
                for j in 0..s.len() {
                    if !dp[j] {
                        continue;
                    }
                    let c = s[j];
                    let ok = match t {
                        Tok::Byte(b) => *b == c,
                        Tok::Any => c != b'/',
                        Tok::Class(r, neg) => {
                            c != b'/' && (r.iter().any(|(a, b)| (*a..=*b).contains(&c)) != *neg)
                        }
                        Tok::Star | Tok::DoubleStar | Tok::DirsSlash => unreachable!(),
                    };
                    if ok {
                        next[j + 1] = true;
                    }
                }
            }
        }
        dp = next;
    }
    dp[s.len()]
}

/// Exact necessary conditions for a plain alternative (no escapes, classes or
/// braces, and every `**` is a whole segment), checked before the full table.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Prefilter {
    /// The alternative is `**`: it matches every path.
    all: bool,
    /// Leading wildcard-free segments: a match starts with these components.
    prefix: Vec<Box<[u8]>>,
    /// `None`: no prefilter (escapes, classes, braces left, or `**` inside a
    /// segment).
    segs: Option<Vec<Option<Box<[u8]>>>>,
    dstar: bool,
    tail: Box<[u8]>,
}

impl Prefilter {
    fn new(pat: &str) -> Prefilter {
        let wild = |c: char| matches!(c, '*' | '?');
        let plain = !pat.contains(['{', '}', '\\', '[', ']'])
            && pat.split('/').all(|seg| seg == "**" || !seg.contains("**"));
        let segs = plain.then(|| {
            pat.split('/')
                .map(|seg| {
                    (!seg.contains(wild)).then(|| seg.as_bytes().to_vec().into_boxed_slice())
                })
                .collect()
        });
        let last = pat.rsplit('/').next().unwrap_or(pat);
        let tail = if plain && !last.contains("**") {
            last.rfind(wild).map_or(last, |i| &last[i + 1..])
        } else {
            ""
        };
        let prefix = if plain {
            pat.split('/')
                .take_while(|seg| !seg.contains(wild) && !seg.is_empty())
                .map(|seg| seg.as_bytes().to_vec().into_boxed_slice())
                .collect()
        } else {
            Vec::new()
        };
        Prefilter {
            all: pat == "**",
            prefix,
            segs,
            dstar: pat.contains("**"),
            tail: tail.as_bytes().to_vec().into_boxed_slice(),
        }
    }

    fn matches(&self, p: &[u8]) -> bool {
        if self.all {
            return true;
        }
        if !self.prefix.is_empty() {
            let mut comps = p.split(|&b| b == b'/');
            if !self
                .prefix
                .iter()
                .all(|l| comps.next().is_some_and(|c| c == &l[..]))
            {
                return false;
            }
        }
        if let Some(segs) = &self.segs {
            if !p.ends_with(&self.tail) {
                return false;
            }
            if self.dstar {
                if !segs
                    .iter()
                    .flatten()
                    .all(|l| p.split(|&b| b == b'/').any(|c| c == &l[..]))
                {
                    return false;
                }
            } else {
                let mut comps = p.split(|&b| b == b'/');
                for s in segs {
                    match (comps.next(), s) {
                        (None, _) => return false,
                        (Some(c), Some(l)) if c != &l[..] => return false,
                        _ => {}
                    }
                }
                if comps.next().is_some() {
                    return false;
                }
            }
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NState {
    Byte(u8),
    Any,
    Class(Vec<(u8, u8)>, bool),
    Star,
    DoubleStar,
    /// Start of `**/`: may match empty, or any run ending in `/`.
    DirSlashEntry,
    /// Inside the run of `**/`; can only leave at a `/` boundary.
    DirSlashRun,
}

fn nfa_from_toks(toks: &[Tok]) -> Vec<NState> {
    let mut out = Vec::new();
    for tok in toks {
        match tok {
            Tok::Byte(b) => out.push(NState::Byte(*b)),
            Tok::Any => out.push(NState::Any),
            Tok::Class(ranges, neg) => out.push(NState::Class(ranges.clone(), *neg)),
            Tok::Star => out.push(NState::Star),
            Tok::DoubleStar => out.push(NState::DoubleStar),
            Tok::DirsSlash => {
                out.push(NState::DirSlashEntry);
                out.push(NState::DirSlashRun);
            }
        }
    }
    out
}

fn token_states(nfa: &[NState], input: &[u8]) -> Vec<bool> {
    let n = nfa.len();
    let mut states = vec![false; n + 1];
    states[0] = true;
    close(nfa, &mut states);
    for &byte in input {
        let mut next = vec![false; n + 1];
        for i in 0..n {
            if !states[i] {
                continue;
            }
            match &nfa[i] {
                NState::Byte(b) => {
                    if *b == byte {
                        next[i + 1] = true;
                    }
                }
                NState::Any => {
                    if byte != b'/' {
                        next[i + 1] = true;
                    }
                }
                NState::Class(ranges, neg) => {
                    if byte != b'/'
                        && (ranges.iter().any(|(a, b)| (*a..=*b).contains(&byte)) != *neg)
                    {
                        next[i + 1] = true;
                    }
                }
                NState::Star => {
                    if byte != b'/' {
                        next[i] = true;
                    }
                }
                NState::DoubleStar => next[i] = true,
                NState::DirSlashEntry => {
                    next[i + 1] = true;
                    if byte == b'/' {
                        next[i + 2] = true;
                    }
                }
                NState::DirSlashRun => {
                    next[i] = true;
                    if byte == b'/' {
                        next[i + 1] = true;
                    }
                }
            }
        }
        close(nfa, &mut next);
        states = next;
    }
    states
}

fn close(nfa: &[NState], states: &mut [bool]) {
    for i in 0..nfa.len() {
        if !states[i] {
            continue;
        }
        match nfa[i] {
            NState::Star | NState::DoubleStar => states[i + 1] = true,
            NState::DirSlashEntry => states[i + 2] = true,
            _ => {}
        }
    }
}

/// A set of `--ignore` globs; matches if any member matches.
///
/// A pattern without `/` matches the file name; a pattern with `/` matches the
/// whole path relative to the trace base.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GlobSet {
    globs: Vec<(Glob, bool)>,
}

impl GlobSet {
    /// Compiles every pattern.
    pub fn new<S: AsRef<str>>(patterns: impl IntoIterator<Item = S>) -> Self {
        GlobSet {
            globs: patterns
                .into_iter()
                .map(|p| {
                    let p = p.as_ref();
                    let normalized = p.strip_prefix("./").unwrap_or(p);
                    let basename_only = !normalized.as_bytes().contains(&b'/');
                    (Glob::new_lenient(p), basename_only)
                })
                .collect(),
        }
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.globs.is_empty()
    }

    /// Whether any glob matches `rel_path`.
    pub fn matches(&self, rel_path: &[u8]) -> bool {
        self.globs.iter().any(|(glob, basename_only)| {
            let path = if *basename_only {
                rel_path
                    .iter()
                    .rposition(|&b| b == b'/')
                    .map_or(rel_path, |i| &rel_path[i + 1..])
            } else {
                rel_path
            };
            glob.matches_bytes(path)
        })
    }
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
        assert!(m("apps/*#build", "apps/web#build"));
        assert!(!m("apps/*#build", "apps/web#test"));
        assert!(matches("**/*.{ts,tsx}", "a/b.tsx"));
        assert!(matches("dist/**", "dist/a/b.js"));
        assert!(matches("[a-c]?.md", "b1.md"));
        assert!(matches("./a.txt", "a.txt"));
    }

    #[test]
    fn leading_dot_slash_is_ignored_for_pattern_and_path() {
        assert!(m("./src/*.rs", "src/x.rs"));
        assert!(m("src/*.rs", "./src/x.rs"));
        assert!(m("./src/*.rs", "./src/x.rs"));
        assert!(matches("./a/{b,c}.ts", "./a/b.ts"));
        assert!(Glob::new_lenient("./a.txt").matches("./a.txt"));
    }

    #[test]
    fn globstar_crosses_directories_and_dirslash_matches_zero() {
        assert!(m(
            "packages/**third/**",
            "packages/b/third/next/package.json"
        ));
        assert!(m("a/**/b", "a/b"));
        assert!(m("a/**/b", "a/x/y/b"));
        assert!(!m("a/**/b", "a/xb"));
        assert!(m(
            "packages/**/third/**",
            "packages/b/third/next/package.json"
        ));
        assert!(!m(
            "packages/**/third/**",
            "packages/b/a0third/next/package.json"
        ));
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
    fn braces_keep_escaped_commas_and_braces() {
        assert_eq!(expand_braces(r"{a\,b,c}"), ["a\\,b", "c"]);
        assert_eq!(expand_braces(r"file\{a,b\}.txt"), [r"file\{a,b\}.txt"]);
        assert!(matches(
            r"{notes\,extra.go,notes\,extra.go/**}",
            "notes,extra.go"
        ));
        assert!(matches(
            r"{notes\,extra.go,notes\,extra.go/**}",
            "notes,extra.go/child.ts"
        ));
        assert!(!matches(r"{notes\,extra.go,notes\,extra.go/**}", "notes"));
        assert!(!matches(
            r"{file\{a\,b\}.txt,file\{a\,b\}.txt/**}",
            "filea.txt"
        ));
        assert!(matches(
            r"{file\{a\,b\}.txt,file\{a\,b\}.txt/**}",
            "file{a,b}.txt"
        ));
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
        assert_eq!(split_static_prefix("src/a/**/*.ts"), ("src/a", "**/*.ts"));
        assert_eq!(split_static_prefix("**/*.ts"), ("", "**/*.ts"));
        assert_eq!(split_static_prefix("src/index.ts"), ("src/index.ts", ""));
        assert_eq!(split_static_prefix("./src/*"), ("src", "*"));
    }

    #[test]
    fn unclosed_opens_error_when_strict_and_are_literal_when_lenient() {
        assert!(Glob::new("a{b").is_err());
        assert!(Glob::new("a[b").is_err());
        let brace = Glob::new_lenient("a{b");
        assert!(brace.matches("a{b"));
        assert!(!brace.matches("ab"));
        let class = Glob::new_lenient("a[b");
        assert!(class.matches("a[b"));
        assert!(!class.matches("ab"));
        assert!(matches("a{b", "a{b"));
        assert!(matches_bounded("a[b", "a[b") == Some(true));
    }

    #[test]
    fn ignore_patterns_match_basename_or_whole_path() {
        let s = GlobSet::new(["*.json", "tmp/**", "src/*.rs"]);
        assert!(s.matches(b"x/y.json"));
        assert!(s.matches(b"tmp/a/b"));
        assert!(s.matches(b"src/a.rs"));
        assert!(!s.matches(b"src/a/b.rs"));
        assert!(!s.matches(b"src/a.txt"));
        assert!(GlobSet::default().is_empty());
        // A slash-free pattern names the file name, not a path suffix.
        let s = GlobSet::new(["a.txt"]);
        assert!(s.matches(b"dir/a.txt"));
        assert!(!s.matches(b"dir/a.txt.bak"));
    }

    #[test]
    fn a_slash_free_pattern_matches_only_the_root_path() {
        assert!(Glob::new_lenient("web").matches("web"));
        assert!(!Glob::new_lenient("web").matches("apps/web"));
        assert!(Glob::new_lenient("apps/*").matches("apps/web"));
        assert!(!Glob::new_lenient("apps/*").matches("apps/web/src"));
    }

    #[test]
    fn strict_and_lenient_agree_on_valid_patterns() {
        let patterns = [
            "src/**/*.ts",
            "src/*.{ts,tsx}",
            "*.json",
            "**",
            "a?c",
            "[a-c]?.md",
            r"a\*b",
            "packages/**third/**",
            "!a",
        ];
        let paths = [
            "src/a.ts",
            "src/x/y/a.tsx",
            "a.json",
            "dir/a.json",
            "a/b/c",
            "abc",
            "b1.md",
            "a*b",
            "packages/b/third/next/package.json",
            "!a",
            "",
        ];
        for pat in patterns {
            let strict = Glob::new(pat).unwrap();
            let lenient = Glob::new_lenient(pat);
            assert_eq!(strict, lenient, "{pat}");
            for path in paths {
                let expected = strict.matches(path);
                assert_eq!(expected, lenient.matches(path), "{pat} {path}");
                assert_eq!(expected, matches(pat, path), "{pat} {path}");
                assert_eq!(Some(expected), matches_bounded(pat, path), "{pat} {path}");
            }
        }
    }

    #[test]
    fn brace_alternatives_stay_in_order() {
        assert_eq!(expand_braces("a{b,c}d"), ["abd", "acd"]);
        assert_eq!(expand_braces("{a,b}{1,2}"), ["a1", "a2", "b1", "b2"]);
        assert_eq!(expand_braces("{a,{b,c}}"), ["a", "b", "c"]);
        assert_eq!(expand_braces("no-braces"), ["no-braces"]);
        assert_eq!(expand_braces("{unclosed"), ["{unclosed"]);
        assert!(matches("src/{a,b}.txt", "src/b.txt"));
        assert!(!matches("src/{a,b}.txt", "src/c.txt"));
        assert_eq!(brace_cover("src/{a,b}.txt"), "src/*.txt");
        assert_eq!(brace_cover("{src/a,lib/b}"), "**");
    }

    #[test]
    fn truncated_brace_cover_keeps_recursive_matches() {
        let pattern = format!("{{**,{}}}.ts", vec!["a"; MAX_ALTERNATIVES].join(","));
        assert!(expand_braces_limited(&pattern).truncated);
        assert!(matches(&pattern, "src/nested/file.ts"));
        assert!(matches_bounded(&pattern, "src/nested/file.ts").is_none());
    }

    #[test]
    fn globstar_prefix_state_uses_full_glob_semantics() {
        let matcher = Glob::new_lenient("packages/**third/**");
        assert!(matcher.prefix_rank("packages/b").is_some());
        assert!(matcher.prefix_rank("packages/b/third").is_some());
        assert_ne!(
            matcher.prefix_state("packages/b"),
            matcher.prefix_state("packages/b/third")
        );
        assert!(matches(
            "packages/**third/**",
            "packages/b/third/next/package.json"
        ));
        // A path that cannot extend to a match stays incompatible.
        assert!(
            Glob::new_lenient("packages/a/**")
                .prefix_rank("packages/b")
                .is_none()
        );
    }

    #[test]
    fn dirslash_states_preserve_segment_boundaries() {
        let matcher = Glob::new_lenient("packages/**/third/**");
        assert!(matcher.prefix_rank("packages/b/a0third").is_some());
        assert!(matcher.prefix_rank("packages/b/third").is_some());
        assert_ne!(
            matcher.prefix_state("packages/b/a0third"),
            matcher.prefix_state("packages/b/third")
        );
        assert!(matches(
            "packages/**/third/**",
            "packages/b/third/next/package.json"
        ));
        assert!(!matches(
            "packages/**/third/**",
            "packages/b/a0third/next/package.json"
        ));
    }

    #[test]
    fn prefix_state_acceptance_matches_matcher() {
        let patterns = [
            "src/**/*.ts",
            "src/*.ts",
            "packages/**/third/**",
            "packages/**third/**",
            "a/**/b",
            "**/*.{ts,tsx}",
            "dist/**",
            "a/*/b",
            "[a-c]?.md",
        ];
        let paths = [
            "src/a.ts",
            "src/x/y/a.ts",
            "src/x/a.ts",
            "packages/b/third/next",
            "packages/b/a0third/next",
            "packages/b/x/third",
            "a/b",
            "a/x/b",
            "a/b.tsx",
            "dist/a/b.js",
            "b1.md",
            "",
        ];
        for pattern in patterns {
            let matcher = Glob::new_lenient(pattern);
            for path in paths {
                let accepted = matcher.alts.iter().any(|alt| {
                    token_states(&alt.nfa, path.as_bytes())
                        .last()
                        .copied()
                        .unwrap_or(false)
                });
                assert_eq!(accepted, matcher.matches(path), "{pattern} {path}");
                assert_eq!(accepted, matches(pattern, path), "{pattern} {path}");
            }
        }
    }

    #[test]
    fn literal_ends_agree_with_the_table() {
        let pats = [
            "",
            "a",
            "a/b",
            "*",
            "**",
            "**/",
            "**/*",
            "a/**/*",
            "a/**",
            "a/*",
            "a/*/b",
            "a/**/b",
            "/x/y/**/*",
            "/x/y/**/*.ts",
            "/x/y/*.d.ts",
            "**/*.ts",
            "a?c",
            "?",
            "a/**/",
            "**/a",
            "a**",
            "**a",
            "a/b/**/c/*.js",
            "*.md",
            "x*y*z",
            "a/**/**/b",
            "a/*/**",
            "aa*a",
            "a*aa",
        ];
        let inputs = [
            "",
            "a",
            "b",
            "a/",
            "a/b",
            "a/b/c",
            "a/x/b",
            "a/x/y/b",
            "/x/y",
            "/x/y/",
            "/x/y/a.ts",
            "/x/y/z/a.ts",
            "/x/yz/a.ts",
            "/x/y/a.d.ts",
            "/x/y/z/a.d.ts",
            "abc",
            "a/c",
            "ac",
            "a/b/q/c/m.js",
            "a/b/c/m.js",
            "x.md",
            "d/x.md",
            "xyz",
            "x1y2z",
            "x/y/z",
            "aa",
            "aaa",
            "aaaa",
            "ab",
            "a/b/",
            "a//b",
            "/",
        ];
        for p in pats {
            let tokens = compile_lenient(p);
            for s in inputs {
                let table = match_one(&tokens, s.as_bytes());
                let via_glob = Glob::new_lenient(p).matches(s);
                assert_eq!(via_glob, table, "pattern {p:?}, input {s:?}");
                assert_eq!(via_glob, matches(p, s), "pattern {p:?}, input {s:?}");
            }
        }
    }

    #[test]
    fn many_stars_are_fast() {
        let p = "*a*a*a*a*a*a*a*a*a*a*a*a*b";
        let s = "a".repeat(200);
        assert!(!m(p, &s));
    }

    #[test]
    fn set() {
        let s = GlobSet::new(["*.log", "tmp/**"]);
        assert!(s.matches(b"x/y.log"));
        assert!(s.matches(b"tmp/a/b"));
        assert!(!s.matches(b"src/a.rs"));
        assert!(GlobSet::default().is_empty());
    }
}
