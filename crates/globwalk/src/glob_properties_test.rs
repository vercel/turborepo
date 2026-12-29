use std::{fmt::Debug, path::MAIN_SEPARATOR_STR, str::FromStr};

use turbopath::{AnchoredSystemPathBuf, RelativeUnixPathBuf};

use crate::{PatternSet, ValidatedGlob, collapse_path, fix_glob_pattern};

const DEFAULT_SEED: u64 = 0x243f_6a88_85a3_08d3;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next() >> 33) as usize % upper
    }
}

#[allow(clippy::disallowed_methods)]
fn settings(default_cases: usize) -> (u64, usize) {
    let seed = std::env::var("TURBO_GLOB_TEST_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_SEED);
    let cases = std::env::var("TURBO_GLOB_TEST_CASES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default_cases);
    (seed, cases)
}

fn minimize<T>(
    initial: &T,
    verify: &mut impl FnMut(&T) -> Result<(), String>,
    shrink: &mut impl FnMut(&T) -> Vec<T>,
) -> T
where
    T: Clone,
{
    let mut current = initial.clone();
    loop {
        let mut improved = false;
        for candidate in shrink(&current) {
            if verify(&candidate).is_err() {
                current = candidate;
                improved = true;
                break;
            }
        }
        if !improved {
            return current;
        }
    }
}

fn run_cases<T, G, V, S>(
    label: &str,
    seed: u64,
    cases: usize,
    mut generate: G,
    mut verify: V,
    mut shrink: S,
) where
    T: Clone + Debug,
    G: FnMut(&mut Rng) -> T,
    V: FnMut(&T) -> Result<(), String>,
    S: FnMut(&T) -> Vec<T>,
{
    let mut rng = Rng::new(seed);
    for index in 0..cases {
        let case = generate(&mut rng);
        if let Err(failure) = verify(&case) {
            let minimal = minimize(&case, &mut verify, &mut shrink);
            panic!(
                "{label} failed at case {index} with seed {seed} ({failure}); input {case:?}; \
                 minimized {minimal:?}"
            );
        }
    }
}

fn token_sequences(alphabet: &[&'static str], max_len: usize) -> Vec<Vec<&'static str>> {
    let mut all = vec![Vec::new()];
    let mut frontier = vec![Vec::new()];
    for _ in 0..max_len {
        let mut next = Vec::new();
        for sequence in &frontier {
            for token in alphabet {
                let mut candidate = sequence.clone();
                candidate.push(*token);
                next.push(candidate);
            }
        }
        all.extend(next.iter().cloned());
        frontier = next;
    }
    all
}

fn normalized_pattern_sequences(
    alphabet: &[&'static str],
    max_len: usize,
) -> Vec<Vec<&'static str>> {
    token_sequences(alphabet, max_len)
        .into_iter()
        .filter(|sequence| !sequence.is_empty())
        .filter(|sequence| {
            sequence
                .iter()
                .all(|segment| *segment == "**" || !segment.contains("**"))
        })
        .filter(|sequence| {
            !sequence
                .windows(2)
                .any(|window| window[0] == "**" && window[1] == "**")
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SegmentToken {
    Literal(char),
    One,
    Star,
}

#[derive(Debug, Clone)]
enum GlobSegment {
    Tree,
    Tokens(Vec<SegmentToken>),
}

#[derive(Debug, Clone)]
struct IndependentGlob {
    segments: Vec<GlobSegment>,
}

impl IndependentGlob {
    fn parse(pattern: &str) -> Result<Self, String> {
        if pattern.is_empty() {
            return Err("empty pattern is outside the defined subset".to_owned());
        }
        let mut segments = Vec::new();
        for raw in pattern.split('/') {
            if raw.is_empty() {
                return Err(format!("empty segment in pattern {pattern:?}"));
            }
            if raw == "**" {
                segments.push(GlobSegment::Tree);
                continue;
            }
            let mut tokens = Vec::new();
            let mut chars = raw.chars();
            while let Some(character) = chars.next() {
                match character {
                    '\\' => {
                        let escaped = chars
                            .next()
                            .ok_or_else(|| format!("dangling escape in pattern {pattern:?}"))?;
                        tokens.push(SegmentToken::Literal(escaped));
                    }
                    '*' => tokens.push(SegmentToken::Star),
                    '?' => tokens.push(SegmentToken::One),
                    other => tokens.push(SegmentToken::Literal(other)),
                }
            }
            segments.push(GlobSegment::Tokens(tokens));
        }
        Ok(Self { segments })
    }

    fn has_syntax(&self) -> bool {
        self.segments.iter().any(|segment| match segment {
            GlobSegment::Tree => true,
            GlobSegment::Tokens(tokens) => tokens
                .iter()
                .any(|token| matches!(token, SegmentToken::One | SegmentToken::Star)),
        })
    }

    fn is_match(&self, path: &str) -> bool {
        let path_segments: Vec<&str> = path.split('/').collect();
        let mut matched = vec![false; path_segments.len() + 1];
        matched[0] = true;
        for segment in &self.segments {
            let mut next = vec![false; path_segments.len() + 1];
            match segment {
                GlobSegment::Tree => {
                    let mut seen = false;
                    for index in 0..=path_segments.len() {
                        seen |= matched[index];
                        next[index] = seen;
                    }
                }
                GlobSegment::Tokens(tokens) => {
                    for (index, path_segment) in path_segments.iter().enumerate() {
                        if matched[index] && match_segment(tokens, path_segment) {
                            next[index + 1] = true;
                        }
                    }
                }
            }
            matched = next;
        }
        matched[path_segments.len()]
    }
}

fn match_segment(tokens: &[SegmentToken], segment: &str) -> bool {
    let chars: Vec<char> = segment.chars().collect();
    let mut matched = vec![false; chars.len() + 1];
    matched[0] = true;
    for token in tokens {
        let mut next = vec![false; chars.len() + 1];
        match token {
            SegmentToken::Literal(expected) => {
                for (index, character) in chars.iter().enumerate() {
                    if matched[index] && character == expected {
                        next[index + 1] = true;
                    }
                }
            }
            SegmentToken::One => {
                for index in 0..chars.len() {
                    if matched[index] {
                        next[index + 1] = true;
                    }
                }
            }
            SegmentToken::Star => {
                let mut seen = false;
                for index in 0..=chars.len() {
                    seen |= matched[index];
                    next[index] = seen;
                }
            }
        }
        matched = next;
    }
    matched[chars.len()]
}

const LITERAL_SEGMENTS: &[&str] = &[
    "a",
    "b",
    "c",
    "src",
    "pkg",
    "node_modules",
    "x.ts",
    "foo",
    "猫",
];
const WILDCARD_SEGMENTS: &[&str] = &["*", "?", "a*", "*b", "a?b", "*.ts", "a*b?", "*?*"];
const PATH_SEGMENTS: &[&str] = &[
    "a",
    "b",
    "c",
    "src",
    "pkg",
    "node_modules",
    "x.ts",
    "foo",
    "猫",
    "*",
    "?",
    "a*b",
    "a?b",
    "[a]",
    "{a}",
];

#[cfg(not(windows))]
const ESCAPED_SEGMENTS: &[&str] = &[r"\*", r"\?", r"a\*b", r"a\?b", r"\[a\]", r"\{a\}", r"a\*"];
#[cfg(windows)]
const ESCAPED_SEGMENTS: &[&str] = &[];

fn random_pattern_segment(rng: &mut Rng, previous_tree: bool) -> String {
    let pick = rng.below(100);
    if !previous_tree && pick < 20 {
        return "**".to_owned();
    }
    if pick < 55 {
        return LITERAL_SEGMENTS[rng.below(LITERAL_SEGMENTS.len())].to_owned();
    }
    if pick < 85 || ESCAPED_SEGMENTS.is_empty() {
        return WILDCARD_SEGMENTS[rng.below(WILDCARD_SEGMENTS.len())].to_owned();
    }
    ESCAPED_SEGMENTS[rng.below(ESCAPED_SEGMENTS.len())].to_owned()
}

#[derive(Clone, Debug)]
struct GlobCase {
    pattern_segments: Vec<String>,
    path_segments: Vec<String>,
}

impl GlobCase {
    fn pattern(&self) -> String {
        self.pattern_segments.join("/")
    }

    fn path(&self) -> String {
        self.path_segments.join("/")
    }

    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        if self.pattern_segments.len() > 1 {
            for index in 0..self.pattern_segments.len() {
                let mut pattern_segments = self.pattern_segments.clone();
                pattern_segments.remove(index);
                out.push(Self {
                    pattern_segments,
                    path_segments: self.path_segments.clone(),
                });
            }
        }
        for index in 0..self.path_segments.len() {
            let mut path_segments = self.path_segments.clone();
            path_segments.remove(index);
            out.push(Self {
                pattern_segments: self.pattern_segments.clone(),
                path_segments,
            });
        }
        for (index, segment) in self.pattern_segments.iter().enumerate() {
            if segment != "a" {
                let mut pattern_segments = self.pattern_segments.clone();
                pattern_segments[index] = "a".to_owned();
                out.push(Self {
                    pattern_segments,
                    path_segments: self.path_segments.clone(),
                });
            }
        }
        for (index, segment) in self.path_segments.iter().enumerate() {
            if segment != "a" {
                let mut path_segments = self.path_segments.clone();
                path_segments[index] = "a".to_owned();
                out.push(Self {
                    pattern_segments: self.pattern_segments.clone(),
                    path_segments,
                });
            }
        }
        out
    }
}

fn verify_glob_case(case: &GlobCase) -> Result<(), String> {
    let pattern = case.pattern();
    let path = case.path();
    let independent = IndependentGlob::parse(&pattern)?;
    let expected = independent.is_match(&path);

    let set = PatternSet::new(&[pattern.as_str()], &[] as &[&str]);
    if set.inclusions().first().map(String::as_str) != Some(pattern.as_str()) {
        return Err(format!(
            "pattern {pattern:?} was normalized to {:?}",
            set.inclusions()
        ));
    }
    let exact = set
        .exact_matcher()
        .map_err(|error| format!("exact matcher failed for {pattern:?}: {error}"))?;
    let actual = exact.is_match(path.as_str());
    if actual != expected {
        return Err(format!(
            "exact pattern={pattern:?} path={path:?} expected={expected} got={actual}"
        ));
    }

    if independent.has_syntax() {
        let matcher = set
            .matcher()
            .map_err(|error| format!("matcher failed for {pattern:?}: {error}"))?;
        let actual = matcher.is_match(path.as_str());
        if actual != expected {
            return Err(format!(
                "matcher pattern={pattern:?} path={path:?} expected={expected} got={actual}"
            ));
        }
    }

    let relative = RelativeUnixPathBuf::new(path.clone()).map_err(|error| error.to_string())?;
    let actual = exact.is_match(&relative);
    if actual != expected {
        return Err(format!(
            "relative typed path pattern={pattern:?} path={path:?} expected={expected} \
             got={actual}"
        ));
    }
    let system = path.replace('/', MAIN_SEPARATOR_STR);
    let anchored =
        AnchoredSystemPathBuf::try_from(system.as_str()).map_err(|error| error.to_string())?;
    let actual = exact.is_match(&anchored);
    if actual != expected {
        return Err(format!(
            "anchored typed path pattern={pattern:?} path={path:?} expected={expected} \
             got={actual}"
        ));
    }
    Ok(())
}

#[test]
fn independent_matcher_agrees_on_small_exhaustive_subset() {
    let patterns = normalized_pattern_sequences(&["a", "b", "*", "?", "**"], 3);
    let paths: Vec<String> = token_sequences(&["a", "b", "a*", "x"], 3)
        .into_iter()
        .map(|segments| segments.join("/"))
        .collect();
    let mut checked = 0usize;
    for pattern_segments in patterns {
        let pattern = pattern_segments.join("/");
        let independent = IndependentGlob::parse(&pattern).unwrap();
        let set = PatternSet::new(&[pattern.as_str()], &[] as &[&str]);
        let exact = set.exact_matcher().unwrap();
        let matcher = independent.has_syntax().then(|| set.matcher().unwrap());
        for path in &paths {
            let expected = independent.is_match(path);
            assert_eq!(
                exact.is_match(path.as_str()),
                expected,
                "exact pattern={pattern:?} path={path:?}"
            );
            if let Some(matcher) = &matcher {
                assert_eq!(
                    matcher.is_match(path.as_str()),
                    expected,
                    "matcher pattern={pattern:?} path={path:?}"
                );
            }
            checked += 1;
        }
    }
    assert!(checked > 10_000, "checked={checked}");
}

#[test]
fn independent_matcher_agrees_with_fast_path_shapes() {
    let patterns = [
        "pkg/dist/**",
        "**/node_modules/**",
        "**/node_modules",
        "pkg/**/dist",
        "pkg/**/dist/**",
        "**",
        "a/b",
        "pkg/*.ts",
        "pkg/**/*.ts",
    ];
    let paths = [
        "",
        "a",
        "a/b",
        "a/b/c",
        "pkg",
        "pkg/dist",
        "pkg/dist/a.js",
        "pkg/dist-other/a",
        "pkg/dist/a/b",
        "pkg/a.ts",
        "pkg/src/a.ts",
        "pkg/node_modules/dist",
        "pkg/src/dist",
        "pkg/src/dist/file",
        "node_modules",
        "node_modules/x",
        "a/node_modules/b",
        "pkg/src/a.log",
    ];
    for pattern in patterns {
        let independent = IndependentGlob::parse(pattern).unwrap();
        let set = PatternSet::new(&[pattern], &[] as &[&str]);
        let exact = set.exact_matcher().unwrap();
        let matcher = set.matcher().unwrap();
        for path in paths {
            let expected = independent.is_match(path);
            assert_eq!(
                exact.is_match(path),
                expected,
                "exact pattern={pattern:?} path={path:?}"
            );
            if independent.has_syntax() {
                assert_eq!(
                    matcher.is_match(path),
                    expected,
                    "matcher pattern={pattern:?} path={path:?}"
                );
            } else {
                let tree = path == pattern || path.strip_prefix(&format!("{pattern}/")).is_some();
                assert_eq!(
                    matcher.is_match(path),
                    tree,
                    "literal matcher pattern={pattern:?} path={path:?}"
                );
            }
        }
    }
}

#[test]
fn independent_matcher_agrees_with_exclusions() {
    let includes = ["**", "pkg/**/*.ts", "**/node_modules/**", "pkg/*"];
    let excludes = ["**/node_modules", "pkg/dist/**", "pkg/*.log", "**/test/**"];
    let paths = [
        "",
        "pkg",
        "pkg/a.ts",
        "pkg/src/a.ts",
        "pkg/a.log",
        "pkg/dist",
        "pkg/dist/a.js",
        "node_modules",
        "node_modules/x/package.json",
        "pkg/node_modules/x/package.json",
        "pkg/test/a.ts",
        "a.log",
    ];
    for include in includes {
        let include_glob = IndependentGlob::parse(include).unwrap();
        for exclude in excludes {
            let exclude_glob = IndependentGlob::parse(exclude).unwrap();
            let exclude_tree = (!exclude.ends_with("/**"))
                .then(|| IndependentGlob::parse(&format!("{exclude}/**")).unwrap());
            let matcher = PatternSet::new(&[include], &[exclude]).matcher().unwrap();
            for path in paths {
                let included = include_glob.is_match(path);
                let excluded = exclude_glob.is_match(path)
                    || exclude_tree
                        .as_ref()
                        .is_some_and(|tree| tree.is_match(path));
                assert_eq!(
                    matcher.is_excluded(path),
                    excluded,
                    "is_excluded include={include:?} exclude={exclude:?} path={path:?}"
                );
                assert_eq!(
                    matcher.is_match(path),
                    included && !excluded,
                    "is_match include={include:?} exclude={exclude:?} path={path:?}"
                );
            }
        }
    }
}

type PatternTokens = Vec<&'static str>;

fn verify_fix_idempotent(tokens: &PatternTokens) -> Result<(), String> {
    let input = tokens.join("/");
    let fixed = fix_glob_pattern(&input).into_owned();
    let again = fix_glob_pattern(&fixed).into_owned();
    if fixed != again {
        return Err(format!("input={input:?} fixed={fixed:?} again={again:?}"));
    }
    Ok(())
}

fn shrink_tokens(tokens: &PatternTokens) -> Vec<PatternTokens> {
    let mut out = Vec::new();
    if tokens.len() > 1 {
        for index in 0..tokens.len() {
            let mut candidate = tokens.clone();
            candidate.remove(index);
            out.push(candidate);
        }
    }
    for (index, token) in tokens.iter().enumerate() {
        if *token != "a" {
            let mut candidate = tokens.clone();
            candidate[index] = "a";
            out.push(candidate);
        }
    }
    out
}

const NORMALIZED_REWRITE_SEGMENTS: &[&str] = &["**", "*", "a", "猫", "?", "*.ts", "a*"];
const MALFORMED_REWRITE_SEGMENTS: &[&str] = &["**a", "a**", "a**b", "**a**"];

fn is_malformed_rewrite_segment(segment: &str) -> bool {
    MALFORMED_REWRITE_SEGMENTS.contains(&segment)
}

#[test]
fn fix_glob_pattern_is_idempotent_on_supported_rewrites() {
    let alphabet: Vec<&'static str> = NORMALIZED_REWRITE_SEGMENTS
        .iter()
        .chain(MALFORMED_REWRITE_SEGMENTS.iter())
        .copied()
        .collect();
    let mut checked = 0;
    for tokens in token_sequences(&alphabet, 3) {
        let malformed = tokens
            .iter()
            .filter(|segment| is_malformed_rewrite_segment(segment))
            .count();
        let adjacent_globstars = tokens
            .windows(2)
            .any(|window| window[0] == "**" && window[1] == "**");
        if malformed > 1 || adjacent_globstars || (malformed == 1 && tokens.contains(&"**")) {
            continue;
        }
        verify_fix_idempotent(&tokens).unwrap();
        checked += 1;
    }
    assert!(checked > 400, "checked={checked}");

    let supported = [
        ("**/**", "**"),
        ("**/**/**", "**"),
        ("**token/foo", "**/*token/foo"),
        ("**token**", "**/*token*/**"),
        ("a**", "a*/**"),
        ("a**b", "a*/**/*b"),
        ("**a", "**/*a"),
        ("a/**", "a/**"),
        ("**/a/**", "**/a/**"),
    ];
    for (input, expected) in supported {
        assert_eq!(fix_glob_pattern(input), expected, "input={input:?}");
        let fixed = fix_glob_pattern(input).into_owned();
        assert_eq!(
            fix_glob_pattern(&fixed),
            fixed,
            "input={input:?} should be idempotent"
        );
    }

    let (seed, cases) = settings(256);
    run_cases(
        "fix_glob_pattern idempotence",
        seed,
        cases,
        |rng| {
            let len = rng.below(6) + 1;
            let mut tokens: PatternTokens = Vec::with_capacity(len);
            let mut has_malformed = false;
            while tokens.len() < len {
                let can_malformed = !has_malformed && !tokens.contains(&"**");
                let segment = if can_malformed && rng.below(2) == 0 {
                    has_malformed = true;
                    MALFORMED_REWRITE_SEGMENTS[rng.below(MALFORMED_REWRITE_SEGMENTS.len())]
                } else {
                    let segment =
                        NORMALIZED_REWRITE_SEGMENTS[rng.below(NORMALIZED_REWRITE_SEGMENTS.len())];
                    let adjacent = segment == "**" && tokens.last() == Some(&"**");
                    if segment == "**" && (adjacent || has_malformed) {
                        "a"
                    } else {
                        segment
                    }
                };
                tokens.push(segment);
            }
            tokens
        },
        verify_fix_idempotent,
        shrink_tokens,
    );
}

#[derive(Clone, Debug)]
struct CollapseCase {
    leading_slash: bool,
    segments: Vec<&'static str>,
}

impl CollapseCase {
    fn input(&self) -> String {
        format!(
            "{}{}",
            if self.leading_slash { "/" } else { "" },
            self.segments.join("/")
        )
    }

    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        if self.leading_slash {
            out.push(Self {
                leading_slash: false,
                segments: self.segments.clone(),
            });
        }
        for index in 0..self.segments.len() {
            let mut segments = self.segments.clone();
            segments.remove(index);
            out.push(Self {
                leading_slash: self.leading_slash,
                segments,
            });
        }
        out
    }
}

fn reference_collapse(raw: &str) -> Option<String> {
    let is_root = raw.starts_with('/');
    let mut changed = false;
    let mut stack: Vec<&str> = Vec::new();
    for segment in raw.trim_start_matches('/').split('/') {
        match segment {
            ".." => {
                stack.pop()?;
                changed = true;
            }
            "." => {
                changed = true;
            }
            other => stack.push(other),
        }
    }
    if !changed {
        return Some(raw.to_owned());
    }
    Some(if is_root {
        format!("/{}", stack.join("/"))
    } else {
        stack.join("/")
    })
}

fn verify_collapse(case: &CollapseCase) -> Result<(), String> {
    let input = case.input();
    let actual = collapse_path(&input).map(|(collapsed, _)| collapsed.into_owned());
    let expected = reference_collapse(&input);
    if actual != expected && !(input.starts_with('/') && expected.as_deref() == Some("/")) {
        return Err(format!(
            "input={input:?} expected={expected:?} actual={actual:?}"
        ));
    }
    if let Some(normalized) = actual {
        let again = collapse_path(&normalized).map(|(collapsed, _)| collapsed.into_owned());
        if again.as_deref() != Some(normalized.as_str()) {
            return Err(format!(
                "input={input:?} normalized={normalized:?} again={again:?}"
            ));
        }
    }
    Ok(())
}

#[test]
fn collapse_path_matches_reference_and_is_idempotent() {
    let alphabet = ["a", "b", ".", "..", ""];
    let mut checked = 0;
    for leading_slash in [false, true] {
        for segments in token_sequences(&alphabet, 3) {
            verify_collapse(&CollapseCase {
                leading_slash,
                segments,
            })
            .unwrap();
            checked += 1;
        }
    }
    assert!(checked > 300, "checked={checked}");

    let (seed, cases) = settings(256);
    let segments_alphabet = ["a", "b", ".", "..", "", "猫"];
    run_cases(
        "collapse_path",
        seed,
        cases,
        |rng| {
            let len = rng.below(9) + 1;
            CollapseCase {
                leading_slash: rng.below(2) == 0,
                segments: (0..len)
                    .map(|_| segments_alphabet[rng.below(segments_alphabet.len())])
                    .collect(),
            }
        },
        verify_collapse,
        |case| case.shrink(),
    );
}

#[derive(Clone, Debug)]
struct ValidatedGlobCase {
    leading_slash: bool,
    segments: Vec<&'static str>,
}

impl ValidatedGlobCase {
    fn input(&self) -> String {
        format!(
            "{}{}",
            if self.leading_slash { "/" } else { "" },
            self.segments.join("/")
        )
    }

    fn shrink(&self) -> Vec<Self> {
        let mut out = Vec::new();
        if self.leading_slash {
            out.push(Self {
                leading_slash: false,
                segments: self.segments.clone(),
            });
        }
        for index in 0..self.segments.len() {
            let mut segments = self.segments.clone();
            segments.remove(index);
            out.push(Self {
                leading_slash: self.leading_slash,
                segments,
            });
        }
        out
    }
}

fn verify_validated_glob(case: &ValidatedGlobCase) -> Result<(), String> {
    let input = case.input();
    let first = ValidatedGlob::from_str(&input).map_err(|error| error.to_string())?;
    let second = ValidatedGlob::from_str(first.as_str()).map_err(|error| error.to_string())?;
    if first.as_str() != second.as_str() {
        return Err(format!(
            "input={input:?} first={:?} second={:?}",
            first.as_str(),
            second.as_str()
        ));
    }
    Ok(())
}

#[test]
fn validated_glob_normalization_is_idempotent() {
    let alphabet = ["a", "b", ".", "..", ""];
    let mut checked = 0;
    for leading_slash in [false, true] {
        for segments in token_sequences(&alphabet, 3) {
            verify_validated_glob(&ValidatedGlobCase {
                leading_slash,
                segments,
            })
            .unwrap();
            checked += 1;
        }
    }
    assert!(checked > 300, "checked={checked}");

    let (seed, cases) = settings(256);
    let segments_alphabet = ["a", "b", ".", "..", "", "猫"];
    run_cases(
        "validated glob normalization",
        seed,
        cases,
        |rng| {
            let len = rng.below(9) + 1;
            ValidatedGlobCase {
                leading_slash: rng.below(2) == 0,
                segments: (0..len)
                    .map(|_| segments_alphabet[rng.below(segments_alphabet.len())])
                    .collect(),
            }
        },
        verify_validated_glob,
        |case| case.shrink(),
    );
}

#[test]
fn independent_matcher_agrees_on_generated_cases() {
    let (seed, cases) = settings(256);
    run_cases(
        "independent glob matcher",
        seed,
        cases,
        |rng| {
            let pattern_len = rng.below(4) + 1;
            let mut pattern_segments = Vec::new();
            let mut previous_tree = false;
            for _ in 0..pattern_len {
                let segment = random_pattern_segment(rng, previous_tree);
                previous_tree = segment == "**";
                pattern_segments.push(segment);
            }
            let path_len = rng.below(5);
            let path_segments = (0..path_len)
                .map(|_| PATH_SEGMENTS[rng.below(PATH_SEGMENTS.len())].to_owned())
                .collect();
            GlobCase {
                pattern_segments,
                path_segments,
            }
        },
        verify_glob_case,
        |case| case.shrink(),
    );
}

#[cfg(not(windows))]
#[test]
fn escaped_metacharacters_match_literally() {
    let metas = [
        '?', '*', '$', ':', '<', '>', '(', ')', '[', ']', '{', '}', ',',
    ];
    for meta in metas {
        let escaped = format!(r"pkg/a\{meta}b");
        let candidate = format!("pkg/a{meta}b");
        let matcher = PatternSet::new(&[escaped.as_str()], &[] as &[&str])
            .exact_matcher()
            .unwrap();
        assert!(
            matcher.is_match(candidate.as_str()),
            "{escaped:?} should match {candidate:?}"
        );
        assert!(
            !matcher.is_match("pkg/axb"),
            "{escaped:?} should not match pkg/axb"
        );
        assert!(
            !crate::is_glob_pattern(&escaped),
            "{escaped:?} should not be reported as a glob pattern"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_separators_are_normalized_and_matched() {
    assert_eq!(fix_glob_pattern(r"pkg\src\*.ts"), "pkg/src/*.ts");
    assert_eq!(fix_glob_pattern(r"pkg\src\"), "pkg/src/");
    assert_eq!(
        ValidatedGlob::from_str(r"pkg\src\..\lib\*.ts")
            .unwrap()
            .as_str(),
        "pkg/lib/*.ts"
    );

    let set = PatternSet::new(&[r"pkg\src\**"], &[] as &[&str]);
    assert_eq!(set.inclusions(), ["pkg/src/**"]);
    let matcher = set.exact_matcher().unwrap();
    assert!(matcher.is_match("pkg/src/a.ts"));
    assert!(matcher.is_match(r"pkg\src\a.ts"));
    assert!(!matcher.is_match("pkg/lib/a.ts"));
}
