use std::{path::MAIN_SEPARATOR_STR, str::FromStr};

use proptest::prelude::*;
use turbopath::{AnchoredSystemPathBuf, RelativeUnixPathBuf};

use crate::{PatternSet, ValidatedGlob, collapse_path, fix_glob_pattern};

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

fn owned_segments(segments: &'static [&'static str]) -> impl Strategy<Value = String> {
    prop::sample::select(segments.to_vec()).prop_map(|segment| segment.to_owned())
}

#[cfg(not(windows))]
fn pattern_segment() -> impl Strategy<Value = String> {
    prop_oneof![
        20 => Just("**".to_owned()),
        35 => owned_segments(LITERAL_SEGMENTS),
        30 => owned_segments(WILDCARD_SEGMENTS),
        15 => owned_segments(ESCAPED_SEGMENTS),
    ]
}

#[cfg(windows)]
fn pattern_segment() -> impl Strategy<Value = String> {
    prop_oneof![
        25 => Just("**".to_owned()),
        42 => owned_segments(LITERAL_SEGMENTS),
        33 => owned_segments(WILDCARD_SEGMENTS),
    ]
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
}

fn glob_case() -> impl Strategy<Value = GlobCase> {
    let pattern = prop::collection::vec(pattern_segment(), 1..5).prop_map(|segments| {
        let mut normalized: Vec<String> = Vec::with_capacity(segments.len());
        for segment in segments {
            if segment == "**" && normalized.last().map(String::as_str) == Some("**") {
                continue;
            }
            normalized.push(segment);
        }
        normalized
    });
    let path = prop::collection::vec(owned_segments(PATH_SEGMENTS), 0..5);
    (pattern, path).prop_map(|(pattern_segments, path_segments)| GlobCase {
        pattern_segments,
        path_segments,
    })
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

const NORMALIZED_WITHOUT_GLOBSTAR: &[&str] = &["*", "a", "猫", "?", "*.ts", "a*"];
const NORMALIZED_REWRITE_SEGMENTS: &[&str] = &["**", "*", "a", "猫", "?", "*.ts", "a*"];
const MALFORMED_REWRITE_SEGMENTS: &[&str] = &["**a", "a**", "a**b", "**a**"];

fn is_malformed_rewrite_segment(segment: &str) -> bool {
    MALFORMED_REWRITE_SEGMENTS.contains(&segment)
}

// `fix_glob_pattern` uses single-match regex `.replace` passes rather than
// `.replace_all`, so idempotence only holds for patterns requiring at most one
// malformed-segment rewrite and no separate `**` / `**/**` collisions.
fn supported_rewrite_tokens(tokens: &[&'static str]) -> bool {
    let malformed = tokens
        .iter()
        .filter(|segment| is_malformed_rewrite_segment(segment))
        .count();
    let adjacent_globstars = tokens
        .windows(2)
        .any(|window| window[0] == "**" && window[1] == "**");
    malformed <= 1 && !adjacent_globstars && !(malformed == 1 && tokens.contains(&"**"))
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
        if !supported_rewrite_tokens(&tokens) {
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
}

fn rewrite_tokens() -> impl Strategy<Value = PatternTokens> {
    let normalized_only = prop::collection::vec(
        prop::sample::select(NORMALIZED_REWRITE_SEGMENTS.to_vec()),
        1..7,
    )
    .prop_map(|tokens| {
        let mut out: PatternTokens = Vec::with_capacity(tokens.len());
        for token in tokens {
            if token == "**" && out.last() == Some(&"**") {
                continue;
            }
            out.push(token);
        }
        out
    });
    let single_malformed = (
        prop::collection::vec(
            prop::sample::select(NORMALIZED_WITHOUT_GLOBSTAR.to_vec()),
            0..6,
        ),
        prop::sample::select(MALFORMED_REWRITE_SEGMENTS.to_vec()),
        any::<prop::sample::Index>(),
    )
        .prop_map(|(mut tokens, malformed, index)| {
            let insert_at = index.index(tokens.len() + 1);
            tokens.insert(insert_at, malformed);
            tokens
        });
    prop_oneof![
        1 => normalized_only,
        1 => single_malformed,
    ]
}

proptest! {
    #[test]
    fn fix_glob_pattern_is_idempotent_on_generated_rewrites(tokens in rewrite_tokens()) {
        prop_assert!(supported_rewrite_tokens(&tokens));
        verify_fix_idempotent(&tokens).map_err(TestCaseError::fail)?;
    }
}

#[derive(Clone, Debug)]
struct SlashPathCase {
    leading_slash: bool,
    segments: Vec<&'static str>,
}

const GENERATED_PATH_SEGMENTS: &[&str] = &["a", "b", ".", "..", "", "猫"];
// `:` is intentionally excluded: `ValidatedGlob::from_str` unconditionally
// escapes `:` to `\:` on Unix (so repeated parsing is not idempotent) and
// rejects `:` on Windows.
const VALIDATED_GLOB_SEGMENTS: &[&str] = &["a", "b", ".", "..", "", "猫", "*", "?", "**"];

fn slash_path_case(alphabet: &'static [&'static str]) -> impl Strategy<Value = SlashPathCase> {
    (
        any::<bool>(),
        prop::collection::vec(prop::sample::select(alphabet.to_vec()), 1..10),
    )
        .prop_map(|(leading_slash, segments)| SlashPathCase {
            leading_slash,
            segments,
        })
}

impl SlashPathCase {
    fn input(&self) -> String {
        format!(
            "{}{}",
            if self.leading_slash { "/" } else { "" },
            self.segments.join("/")
        )
    }
}

fn reference_collapse(raw: &str) -> Option<(String, usize)> {
    let is_root = raw.starts_with('/');
    let mut changed = false;
    let mut lowest_index: Option<usize> = None;
    let mut stack: Vec<&str> = Vec::new();
    for segment in raw.trim_start_matches('/').split('/') {
        match segment {
            ".." => {
                stack.pop()?;
                changed = true;
                lowest_index = Some(lowest_index.map_or(stack.len(), |prev| prev.min(stack.len())));
            }
            "." => {
                changed = true;
                lowest_index = Some(lowest_index.map_or(stack.len(), |prev| prev.min(stack.len())));
            }
            other => {
                stack.push(other);
                if let Some(lowest) = lowest_index.as_mut() {
                    *lowest = (*lowest).min(stack.len());
                }
            }
        }
    }
    let lowest = lowest_index.unwrap_or(stack.len());
    if !changed {
        return Some((raw.to_owned(), lowest));
    }
    // When a rooted path collapses all the way to an empty stack (e.g. `/.` or
    // `/a/..`), `collapse_path` joins `once("").chain([])` to `""` rather than
    // `"/"`.
    let collapsed = if is_root && !stack.is_empty() {
        format!("/{}", stack.join("/"))
    } else {
        stack.join("/")
    };
    Some((collapsed, lowest))
}

fn verify_collapse(case: &SlashPathCase) -> Result<(), String> {
    let input = case.input();
    let actual = collapse_path(&input).map(|(collapsed, lowest)| (collapsed.into_owned(), lowest));
    let expected = reference_collapse(&input);
    if actual != expected {
        return Err(format!(
            "input={input:?} expected={expected:?} actual={actual:?}"
        ));
    }
    if let Some((normalized, _)) = actual {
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
            verify_collapse(&SlashPathCase {
                leading_slash,
                segments,
            })
            .unwrap();
            checked += 1;
        }
    }
    assert!(checked > 300, "checked={checked}");
    assert_eq!(
        collapse_path("/a/b/c/../../d/e/f/g/h/i/../j")
            .map(|(collapsed, lowest)| (collapsed.into_owned(), lowest)),
        Some(("/a/d/e/f/g/h/j".to_owned(), 1)),
    );
}

proptest! {
    #[test]
    fn collapse_path_matches_reference_and_is_idempotent_on_generated_cases(
        case in slash_path_case(GENERATED_PATH_SEGMENTS),
    ) {
        verify_collapse(&case).map_err(TestCaseError::fail)?;
    }
}

fn verify_validated_glob(case: &SlashPathCase) -> Result<(), String> {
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
    let alphabet = ["a", "b", ".", "..", "", "*"];
    let mut checked = 0;
    for leading_slash in [false, true] {
        for segments in token_sequences(&alphabet, 3) {
            verify_validated_glob(&SlashPathCase {
                leading_slash,
                segments,
            })
            .unwrap();
            checked += 1;
        }
    }
    assert!(checked > 500, "checked={checked}");
}

proptest! {
    #[test]
    fn validated_glob_normalization_is_idempotent_on_generated_cases(
        case in slash_path_case(VALIDATED_GLOB_SEGMENTS),
    ) {
        verify_validated_glob(&case).map_err(TestCaseError::fail)?;
    }
}

proptest! {
    #[test]
    fn independent_matcher_agrees_on_generated_cases(case in glob_case()) {
        verify_glob_case(&case).map_err(TestCaseError::fail)?;
    }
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
