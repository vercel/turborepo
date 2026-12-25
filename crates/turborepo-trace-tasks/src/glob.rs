//! A small glob matcher for task globs (turbo `inputs`/`outputs`, tsconfig
//! `include`, `--tasks` patterns).
//!
//! Syntax: `*` (any run without `/`), `**` (any run, including `/`; `**/` also
//! matches zero directories), `?` (one byte except `/`), `[abc]`/`[a-z]`/`[!a]`
//! classes and `{a,b}` alternatives (expanded up front, nested allowed).
//! Patterns match the whole path; a leading `./` is ignored. Matching is a DP
//! over (pattern, input), so it is polynomial.

/// Whether `path` (relative, `/`-separated) matches `pattern`.
pub fn matches(pattern: &str, path: &str) -> bool {
    let path = path.strip_prefix("./").unwrap_or(path);
    expand_braces(pattern).iter().any(|p| {
        match_one(
            p.strip_prefix("./").unwrap_or(p).as_bytes(),
            path.as_bytes(),
        )
    })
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
    Some(exp.alts.iter().any(|p| {
        match_one(
            p.strip_prefix("./").unwrap_or(p).as_bytes(),
            path.as_bytes(),
        )
    }))
}

/// Whether `s` contains glob syntax.
pub fn is_glob(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'[' | b'{'))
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

/// The most alternatives one pattern may expand to before the rest is covered
/// rather than dropped.
const MAX_BRACE_ALTS: usize = 256;

/// Brace groups opened while expanding one pattern.
const MAX_BRACE_GROUPS: usize = 4_096;

/// Bytes of intermediate and result strings one expansion may allocate.
const MAX_BRACE_BYTES: usize = 1 << 20;

/// Group scans and expansions one pattern may perform.
const MAX_BRACE_WORK: usize = 100_000;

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
    over: bool,
}

impl BraceBudget {
    fn new() -> Self {
        Self {
            groups: MAX_BRACE_GROUPS,
            bytes: MAX_BRACE_BYTES,
            work: MAX_BRACE_WORK,
            over: false,
        }
    }

    fn take(&mut self, kind: BudgetKind, n: usize) -> bool {
        if self.over {
            return false;
        }
        let slot = match kind {
            BudgetKind::Groups => &mut self.groups,
            BudgetKind::Bytes => &mut self.bytes,
            BudgetKind::Work => &mut self.work,
        };
        if *slot < n {
            self.over = true;
            *slot = 0;
            return false;
        }
        *slot -= n;
        true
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
    Unclosed,
    Group {
        open: usize,
        close: usize,
        commas: Vec<usize>,
    },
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
    let mut budget = BraceBudget::new();
    // The input itself is one copy, as the unexpanded result was. Further
    // alternatives have to fit in the byte budget before they are allocated.
    if p.len() > budget.bytes {
        budget.bytes = 0;
        if p.contains('{') {
            budget.over = true;
        }
    } else {
        budget.bytes -= p.len();
    }
    let mut pending = vec![p.to_string()];
    let mut out = Vec::new();
    let mut truncated = false;
    let mut unclosed = false;
    while let Some(cur) = pending.pop() {
        if budget.over {
            truncated = true;
            break;
        }
        if !budget.take(BudgetKind::Work, 1) {
            truncated = true;
            break;
        }
        match find_group(&cur) {
            FoundGroup::None => {
                if out.len() >= MAX_BRACE_ALTS {
                    truncated = true;
                    break;
                }
                out.push(cur);
            }
            FoundGroup::Unclosed => {
                unclosed = true;
                break;
            }
            FoundGroup::Group {
                open,
                close,
                commas,
            } => {
                if !budget.take(BudgetKind::Groups, 1) || !budget.take(BudgetKind::Work, 1) {
                    truncated = true;
                    break;
                }
                let mut built = Vec::new();
                let mut start = open + 1;
                for end in commas.into_iter().chain([close]) {
                    let next_len = open + (end - start) + (cur.len() - close - 1);
                    if !budget.take(BudgetKind::Work, 1)
                        || !budget.take(BudgetKind::Bytes, next_len)
                    {
                        truncated = true;
                        break;
                    }
                    let mut next = String::with_capacity(next_len);
                    next.push_str(&cur[..open]);
                    next.push_str(&cur[start..end]);
                    next.push_str(&cur[close + 1..]);
                    built.push(next);
                    start = end + 1;
                }
                if truncated {
                    break;
                }
                for next in built.into_iter().rev() {
                    pending.push(next);
                }
            }
        }
    }
    if unclosed {
        return BraceExpand {
            alts: vec![p.to_string()],
            truncated: false,
        };
    }
    if truncated || budget.over {
        return BraceExpand {
            alts: Vec::new(),
            truncated: true,
        };
    }
    BraceExpand {
        alts: out,
        truncated: false,
    }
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
                        open: i,
                        close,
                        commas,
                    },
                    None => FoundGroup::Unclosed,
                };
            }
            _ => i += 1,
        }
    }
    FoundGroup::None
}

#[derive(Clone, Debug)]
enum Tok {
    Byte(u8),
    Any,
    Star,
    DoubleStar,
    DirsSlash,
    Class(Vec<(u8, u8)>, bool),
}

fn compile(p: &[u8]) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            b'*' if p.get(i + 1) == Some(&b'*') => {
                if p.get(i + 2) == Some(&b'/') {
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
                let mut j = i + 1;
                let neg = matches!(p.get(j), Some(b'!' | b'^'));
                if neg {
                    j += 1;
                }
                let start = j;
                while j < p.len() && (p[j] != b']' || j == start) {
                    j += 1;
                }
                if j >= p.len() {
                    toks.push(Tok::Byte(b'['));
                    i += 1;
                    continue;
                }
                let body = &p[start..j];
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
            b'\\' if i + 1 < p.len() => {
                toks.push(Tok::Byte(p[i + 1]));
                i += 2;
            }
            c => {
                toks.push(Tok::Byte(c));
                i += 1;
            }
        }
    }
    toks
}

fn match_one(pattern: &[u8], s: &[u8]) -> bool {
    let toks = compile(pattern);
    // dp[j]: tokens[..i] match s[..j].
    let mut dp = vec![false; s.len() + 1];
    dp[0] = true;
    for t in &toks {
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
                        _ => unreachable!(),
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

/// How many leading segments of `pattern` can be matched by `rel` as a prefix
/// of some descendant path (higher is more specific). `None` when `rel` is
/// incompatible with the pattern's anchored prefix.
///
/// Compatibility is decided by the glob's full byte-level automaton
/// ([`GlobMatcher`]), so `**` crossing directory boundaries matches with the
/// same semantics as [`matches`].
pub fn prefix_rank(pattern: &str, rel: &str) -> Option<usize> {
    GlobMatcher::new(pattern).prefix_rank(rel)
}

/// The full glob automaton's state after `rel`, encoded as words of bits.
/// Two paths with equal states match the same descendants.
pub fn prefix_state(pattern: &str, rel: &str) -> Vec<u64> {
    GlobMatcher::new(pattern).prefix_state(rel)
}

/// A compiled task glob's byte-level automaton over a path prefix.
#[derive(Clone, Debug)]
pub(crate) struct GlobMatcher {
    alternatives: Vec<Vec<NState>>,
}

#[derive(Clone, Debug)]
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

impl GlobMatcher {
    pub(crate) fn new(pattern: &str) -> Self {
        let alternatives = expand_braces(pattern)
            .into_iter()
            .map(|p| nfa_from_toks(&compile(p.strip_prefix("./").unwrap_or(&p).as_bytes())))
            .collect();
        Self { alternatives }
    }

    pub(crate) fn eval(&self, path: &str) -> (Option<usize>, Vec<u64>) {
        let path = path.strip_prefix("./").unwrap_or(path);
        let mut rank = None;
        let mut state = Vec::new();
        for nfa in &self.alternatives {
            let states = token_states(nfa, path.as_bytes());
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

    pub(crate) fn prefix_rank(&self, path: &str) -> Option<usize> {
        self.eval(path).0
    }

    pub(crate) fn prefix_state(&self, path: &str) -> Vec<u64> {
        self.eval(path).1
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        assert!(matches("src/**/*.ts", "src/a.ts"));
        assert!(matches("src/**/*.ts", "src/x/y/a.ts"));
        assert!(!matches("src/*.ts", "src/x/a.ts"));
        assert!(matches("**/*.{ts,tsx}", "a/b.tsx"));
        assert!(matches("dist/**", "dist/a/b.js"));
        assert!(matches("apps/*#build", "apps/web#build"));
        assert!(!matches("apps/*#build", "apps/web#test"));
        assert!(matches("[a-c]?.md", "b1.md"));
        assert!(matches("./a.txt", "a.txt"));
        assert!(matches("**", "x/y"));
    }

    #[test]
    fn prefixes() {
        assert_eq!(split_static_prefix("src/a/**/*.ts"), ("src/a", "**/*.ts"));
        assert_eq!(split_static_prefix("**/*.ts"), ("", "**/*.ts"));
        assert_eq!(split_static_prefix("src/index.ts"), ("src/index.ts", ""));
        assert_eq!(split_static_prefix("./src/*"), ("src", "*"));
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
    fn globstar_prefix_state_uses_full_glob_semantics() {
        let matcher = GlobMatcher::new("packages/**third/**");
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
            GlobMatcher::new("packages/a/**")
                .prefix_rank("packages/b")
                .is_none()
        );
    }

    #[test]
    fn dirslash_states_preserve_segment_boundaries() {
        let matcher = GlobMatcher::new("packages/**/third/**");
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
    fn truncated_brace_cover_keeps_recursive_matches() {
        let pattern = format!("{{**,{}}}.ts", vec!["a"; MAX_BRACE_ALTS].join(","));
        assert!(expand_braces_limited(&pattern).truncated);
        assert!(matches(&pattern, "src/nested/file.ts"));
        assert!(matches_bounded(&pattern, "src/nested/file.ts").is_none());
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
            let matcher = GlobMatcher::new(pattern);
            for path in paths {
                let accepted = matcher.alternatives.iter().any(|nfa| {
                    token_states(nfa, path.as_bytes())
                        .last()
                        .copied()
                        .unwrap_or(false)
                });
                assert_eq!(accepted, matches(pattern, path), "{pattern} {path}");
            }
        }
    }
}
