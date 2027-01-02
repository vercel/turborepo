#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::collections::BTreeMap;

use proptest::{
    prelude::*,
    test_runner::{FileFailurePersistence, contextualize_config},
};
use turborepo_env::{CompiledWildcards, EnvironmentVariableMap, WildcardMapCache, WildcardMaps};

const DEFAULT_GENERATED_CASES: u32 = 64;
const EXTENDED_GENERATED_CASES: u32 = 2_000;

const CANDIDATE_NAMES: &[&str] = &[
    "",
    "FOO",
    "FOOD",
    "FOOBAR",
    "FOO_BAR",
    "FOO*",
    "FOO\n",
    "FOO\r",
    "BAR",
    "BAR_FOO",
    "!BANG",
    "!BANG_MORE",
    "!!BANG",
    "A",
    "AB",
    "A*B",
    "A\\B",
    "F*",
    "ProgramFiles(x86)",
    "A.B+$^[]{}?",
    "é東京",
    "É東京",
    "A\nB",
    "A\rB",
    "SHELL",
    "shell",
    "ſHELL",
    "DOCKER_HOST",
    "DOCKER_HOST",
    "foo",
    "UNRELATED",
    "ZZZ_UNRELATED",
];

const PATTERN_BASES: &[&str] = &[
    "FOO",
    "FOOD",
    "FOO_BAR",
    "FOO*",
    "BAR",
    "BA",
    "!BANG",
    "!BANG_",
    "!!BANG",
    "A",
    "AB",
    "A*B",
    "A\\B",
    "F*",
    "A.B+$^[]{}?",
    "ProgramFiles(",
    "é",
    "é東京",
    "SHELL",
    "shell",
    "DOCKER_HOST",
    "foo",
    "",
    "UNRELATED",
    "ZZZ_",
    "NO_MATCH",
];

const PATTERN_SUFFIXES: &[&str] = &["", "O", "D", "_MORE", "é", "\r", "\n", "x*y", "\\"];

const WEIRD_PATTERNS: &[&str] = &[
    "*",
    "!*",
    "**",
    "!**",
    "F**O*",
    "*é*",
    "!A*B",
    "FOO\\*",
    "\\*",
    "\\\\*",
    "A\\B",
    "\\!BANG*",
    "!!BANG_MORE*",
    "",
    "!",
    "ProgramFiles(*",
    "A.B+$^[]{}?*",
    "A\n*",
    "A\r*",
    "FOO\r*",
    "*\\*",
];

const GENERATED_VALUES: &[&str] = &["", "v", "1", "value", "é東京", "line1\nline2", " sp "];

const IRRELEVANT_CANDIDATES: &[&str] = &[
    "TURBO_IRRELEVANT",
    "UNRELATED_ADDITION",
    "OTHER_VARIABLE",
    "ZZZ_NEVER_MATCHES",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Case {
    env: Vec<(String, String)>,
    patterns: Vec<String>,
}

impl Case {
    fn to_env(&self) -> EnvironmentVariableMap {
        EnvironmentVariableMap::from(
            self.env
                .iter()
                .cloned()
                .collect::<std::collections::HashMap<_, _>>(),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    Literal(char),
    Wildcard,
}

fn split_pattern(pattern: &str) -> (bool, &str) {
    if let Some(rest) = pattern.strip_prefix('!') {
        (true, rest)
    } else if pattern.starts_with("\\!") {
        (false, &pattern[1..])
    } else {
        (false, pattern)
    }
}

fn tokenize(body: &str) -> Vec<Token> {
    let chars: Vec<char> = body.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\\' && chars.get(index + 1) == Some(&'*') {
            tokens.push(Token::Literal('*'));
            index += 2;
        } else if chars[index] == '*' {
            tokens.push(Token::Wildcard);
            index += 1;
        } else {
            tokens.push(Token::Literal(chars[index]));
            index += 1;
        }
    }
    tokens
}

fn simple_case_fold_equal(left: char, right: char) -> bool {
    if left == right {
        return true;
    }
    // U+0131 (LATIN SMALL LETTER DOTLESS I) uppercases to 'I', but Unicode
    // simple case folding does not fold it with 'I'/'i'.
    if left == '\u{0131}' || right == '\u{0131}' {
        return false;
    }
    left.to_lowercase().eq(right.to_lowercase())
        || left.to_uppercase().eq(right.to_uppercase())
        || left
            .to_uppercase()
            .flat_map(char::to_lowercase)
            .eq(right.to_uppercase().flat_map(char::to_lowercase))
}

fn chars_equal(left: char, right: char) -> bool {
    left == right || (cfg!(windows) && simple_case_fold_equal(left, right))
}

fn tokens_match(tokens: &[Token], name: &str) -> bool {
    let name_chars: Vec<char> = name.chars().collect();
    let token_count = tokens.len();
    let name_count = name_chars.len();
    let mut table = vec![vec![false; name_count + 1]; token_count + 1];
    table[token_count][name_count] = true;
    for token_index in (0..token_count).rev() {
        match tokens[token_index] {
            Token::Literal(expected) => {
                for name_index in 0..name_count {
                    table[token_index][name_index] = chars_equal(expected, name_chars[name_index])
                        && table[token_index + 1][name_index + 1];
                }
            }
            Token::Wildcard => {
                // A wildcard stops at LF, mirroring the regex dot.
                table[token_index][name_count] = table[token_index + 1][name_count];
                for name_index in (0..name_count).rev() {
                    table[token_index][name_index] = table[token_index + 1][name_index]
                        || (name_chars[name_index] != '\n' && table[token_index][name_index + 1]);
                }
            }
        }
    }
    table[0][0]
}

fn pattern_matches(pattern: &str, name: &str) -> bool {
    let (_, body) = split_pattern(pattern);
    tokens_match(&tokenize(body), name)
}

fn expected_matching(
    env: &[(String, String)],
    patterns: &[String],
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let parsed: Vec<(bool, Vec<Token>)> = patterns
        .iter()
        .map(|pattern| {
            let (excluded, body) = split_pattern(pattern);
            (excluded, tokenize(body))
        })
        .collect();
    let mut inclusions = BTreeMap::new();
    let mut exclusions = BTreeMap::new();
    for (name, value) in env {
        for (excluded, tokens) in &parsed {
            if tokens_match(tokens, name) {
                if *excluded {
                    exclusions.insert(name.clone(), value.clone());
                } else {
                    inclusions.insert(name.clone(), value.clone());
                }
            }
        }
    }
    (inclusions, exclusions)
}

fn resolved_matching(
    inclusions: &BTreeMap<String, String>,
    exclusions: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    inclusions
        .iter()
        .filter(|(name, _)| !exclusions.contains_key(*name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn map_pairs(map: &EnvironmentVariableMap) -> BTreeMap<String, String> {
    map.iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn compare_map(
    label: &str,
    expected: &BTreeMap<String, String>,
    actual: &EnvironmentVariableMap,
) -> Result<(), String> {
    let actual = map_pairs(actual);
    if &actual != expected {
        return Err(format!(
            "{label}\n  expected {expected:?}\n  actual   {actual:?}"
        ));
    }
    Ok(())
}

fn compare_wildcard_maps(
    expected_inclusions: &BTreeMap<String, String>,
    expected_exclusions: &BTreeMap<String, String>,
    actual: &WildcardMaps,
    patterns: &[String],
) -> Result<(), String> {
    compare_map(
        &format!("inclusions for patterns {patterns:?}"),
        expected_inclusions,
        &actual.inclusions,
    )?;
    compare_map(
        &format!("exclusions for patterns {patterns:?}"),
        expected_exclusions,
        &actual.exclusions,
    )
}

fn check_case(case: &Case) -> Result<(), String> {
    let patterns = &case.patterns;
    let env = case.to_env();
    let (expected_inclusions, expected_exclusions) = expected_matching(&case.env, patterns);
    let expected_resolved = resolved_matching(&expected_inclusions, &expected_exclusions);

    let unresolved = env
        .wildcard_map_from_wildcards_unresolved(patterns)
        .map_err(|error| format!("unexpected unresolved matching error: {error}"))?;
    compare_wildcard_maps(
        &expected_inclusions,
        &expected_exclusions,
        &unresolved,
        patterns,
    )?;

    let resolved = env
        .from_wildcards(patterns)
        .map_err(|error| format!("unexpected resolved matching error: {error}"))?;
    compare_map(
        &format!("resolved selection for patterns {patterns:?}"),
        &expected_resolved,
        &resolved,
    )?;

    let compiled = CompiledWildcards::compile(patterns)
        .map_err(|error| format!("unexpected compiled pattern error: {error}"))?;
    compare_map(
        &format!("compiled selection for patterns {patterns:?}"),
        &expected_resolved,
        &env.from_compiled_wildcards(&compiled),
    )?;

    let cache = WildcardMapCache::default();
    for attempt in 0..2 {
        let cached = cache
            .get_or_compute(&env, patterns)
            .map_err(|error| format!("unexpected cached matching error: {error}"))?;
        compare_wildcard_maps(
            &expected_inclusions,
            &expected_exclusions,
            &cached.maps,
            patterns,
        )?;
        compare_map(
            &format!("cached resolved selection attempt {attempt} for patterns {patterns:?}"),
            &expected_resolved,
            &cached.resolved,
        )?;
    }

    if let Some(name) = IRRELEVANT_CANDIDATES.iter().copied().find(|name| {
        !case.env.iter().any(|(existing, _)| existing == name)
            && !patterns
                .iter()
                .any(|pattern| pattern_matches(pattern, name))
    }) {
        let mut augmented_env = env.clone();
        augmented_env.insert(name.to_string(), "irrelevant".to_string());
        let augmented_unresolved = augmented_env
            .wildcard_map_from_wildcards_unresolved(patterns)
            .map_err(|error| format!("unexpected augmented matching error: {error}"))?;
        compare_wildcard_maps(
            &expected_inclusions,
            &expected_exclusions,
            &augmented_unresolved,
            patterns,
        )?;
        let augmented_resolved = augmented_env
            .from_wildcards(patterns)
            .map_err(|error| format!("unexpected augmented resolved error: {error}"))?;
        compare_map(
            &format!("irrelevant addition {name:?} for patterns {patterns:?}"),
            &expected_resolved,
            &augmented_resolved,
        )?;
    }

    Ok(())
}

fn pattern_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        1 => (0..WEIRD_PATTERNS.len())
            .prop_map(|index| WEIRD_PATTERNS[index].to_string()),
        5 => (
            0..PATTERN_BASES.len(),
            0..PATTERN_SUFFIXES.len(),
            0u8..7,
            any::<bool>(),
        )
            .prop_map(|(base, suffix, shape, negated)| {
                let base = PATTERN_BASES[base];
                let suffix = PATTERN_SUFFIXES[suffix];
                let body = match shape {
                    0 => base.to_string(),
                    1 => format!("{base}*"),
                    2 => format!("{base}*{suffix}"),
                    3 => format!("{base}{suffix}"),
                    4 => format!("\\!{base}{suffix}"),
                    5 => format!("{base}\\*{suffix}"),
                    _ => format!("{}*{suffix}", base.replace('*', "\\*")),
                };
                if negated { format!("!{body}") } else { body }
            }),
    ]
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        prop::collection::vec((0..CANDIDATE_NAMES.len(), 0..GENERATED_VALUES.len()), 0..7),
        prop::option::of((0u8..4, 0..GENERATED_VALUES.len())),
        prop::collection::vec(pattern_strategy(), 0..6),
    )
        .prop_map(|(entries, extra, patterns)| {
            let mut env = BTreeMap::new();
            for (name, value) in entries {
                env.insert(
                    CANDIDATE_NAMES[name].to_string(),
                    GENERATED_VALUES[value].to_string(),
                );
            }
            if let Some((index, value)) = extra {
                env.insert(
                    format!("EXTRA_{index}"),
                    GENERATED_VALUES[value].to_string(),
                );
            }
            Case {
                env: env.into_iter().collect(),
                patterns,
            }
        })
}

fn check_generated_case(case: &Case) -> Result<(), TestCaseError> {
    check_case(case).map_err(|failure| TestCaseError::fail(format!("{failure}\ncase: {case:#?}")))
}

fn named_case(env: &[(&str, &str)], patterns: &[&str]) -> Case {
    Case {
        env: env
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect(),
        patterns: patterns
            .iter()
            .map(|pattern| (*pattern).to_string())
            .collect(),
    }
}

struct NamedCase {
    label: &'static str,
    env: &'static [(&'static str, &'static str)],
    patterns: &'static [&'static str],
    expected_resolved: &'static [(&'static str, &'static str)],
}

#[test]
fn named_cases_match_independent_matching() {
    let cases = [
        NamedCase {
            label: "empty values and exact selections",
            env: &[("FOO", ""), ("BAR", ""), ("FOOD", "x")],
            patterns: &["FOO", "BAR"],
            expected_resolved: &[("BAR", ""), ("FOO", "")],
        },
        NamedCase {
            label: "overlapping includes and exclusions",
            env: &[("FOO", "1"), ("FOOD", "2"), ("FOOBAR", "3")],
            patterns: &["FOO*", "FOOBAR", "!FOOD", "!FOOBAR"],
            expected_resolved: &[("FOO", "1")],
        },
        NamedCase {
            label: "empty pattern list",
            env: &[("FOO", ""), ("BAR", "1")],
            patterns: &[],
            expected_resolved: &[],
        },
        NamedCase {
            label: "exclusions only",
            env: &[("FOO", "1"), ("BAR", "2")],
            patterns: &["!FOO"],
            expected_resolved: &[],
        },
        NamedCase {
            label: "escaped literal bang star and backslash",
            env: &[
                ("!BANG", "a"),
                ("!BANG_MORE", "b"),
                ("!!BANG", "c"),
                ("BANG", "d"),
                ("FOO*", "e"),
                ("A*B", "f"),
                ("A\\B", "g"),
                ("AB", "h"),
                ("\\*", "i"),
            ],
            patterns: &[
                "\\!BANG*",
                "!!BANG_MORE*",
                "FOO\\*",
                "A\\*B",
                "A\\B",
                "\\\\*",
            ],
            expected_resolved: &[
                ("!BANG", "a"),
                ("A*B", "f"),
                ("A\\B", "g"),
                ("FOO*", "e"),
                ("\\*", "i"),
            ],
        },
        NamedCase {
            label: "newline wildcard boundary and overlapping exclusions",
            env: &[
                ("FOO", "a"),
                ("FOO\n", "b"),
                ("FOO\r", "c"),
                ("FOOé東京", "d"),
                ("A\nB", "e"),
                ("A\nB_suffix", "f"),
                ("A\nB_suffix\n", "g"),
                ("A\rB_suffix", "h"),
            ],
            patterns: &["FOO*", "!FOO\r", "FOO\r", "A\nB*", "A\r*"],
            expected_resolved: &[
                ("A\nB", "e"),
                ("A\nB_suffix", "f"),
                ("A\rB_suffix", "h"),
                ("FOO", "a"),
                ("FOOé東京", "d"),
            ],
        },
        NamedCase {
            label: "regex metacharacters and unicode literal prefixes",
            env: &[
                ("ProgramFiles(x86)", "a"),
                ("A.B+$^[]{}?", "b"),
                ("A.B+$^[]{}?_more", "c"),
                ("é東京", "d"),
                ("é東京_more", "e"),
                ("AXB", "f"),
            ],
            patterns: &["ProgramFiles(*", "A.B+$^[]{}?*", "é*"],
            expected_resolved: &[
                ("A.B+$^[]{}?", "b"),
                ("A.B+$^[]{}?_more", "c"),
                ("ProgramFiles(x86)", "a"),
                ("é東京", "d"),
                ("é東京_more", "e"),
            ],
        },
        NamedCase {
            label: "empty prefix and arbitrary wildcard exclusions",
            env: &[
                ("FOO", "a"),
                ("FOOBAR", "b"),
                ("F_O_X", "c"),
                ("A_B", "d"),
                ("xéy", "e"),
                ("BAR", "f"),
            ],
            patterns: &["*", "!FOO*", "!A*B"],
            expected_resolved: &[("BAR", "f"), ("F_O_X", "c"), ("xéy", "e")],
        },
        NamedCase {
            label: "multi-star and infix wildcards",
            env: &[("FOO", "a"), ("F_O_X", "b"), ("xéy", "c"), ("A_B", "d")],
            patterns: &["F**O*", "*é*", "!A*B"],
            expected_resolved: &[("FOO", "a"), ("F_O_X", "b"), ("xéy", "c")],
        },
        NamedCase {
            label: "irrelevant additions",
            env: &[("FOO", "1"), ("UNRELATED", "2"), ("ZZZ_UNRELATED", "")],
            patterns: &["FOO"],
            expected_resolved: &[("FOO", "1")],
        },
        NamedCase {
            label: "empty names",
            env: &[("", "empty-name"), ("FOO", "1")],
            patterns: &["", "!"],
            expected_resolved: &[],
        },
        NamedCase {
            label: "case sensitivity and windows unicode folding",
            env: &[
                ("é東京", "a"),
                ("É東京", "b"),
                ("SHELL", "c"),
                ("shell", "g"),
                ("ſHELL", "d"),
                ("DOCKER_HOST", "e"),
                ("DOCKER_HOST", "f"),
            ],
            patterns: &["é東京", "SHELL", "DOCKER_HOST"],
            expected_resolved: if cfg!(windows) {
                &[
                    ("DOCKER_HOST", "e"),
                    ("DOCKER_HOST", "f"),
                    ("SHELL", "c"),
                    ("shell", "g"),
                    ("É東京", "b"),
                    ("é東京", "a"),
                    ("ſHELL", "d"),
                ]
            } else {
                &[("DOCKER_HOST", "e"), ("SHELL", "c"), ("é東京", "a")]
            },
        },
    ];

    for named in &cases {
        let case = named_case(named.env, named.patterns);
        let (expected_inclusions, expected_exclusions) =
            expected_matching(&case.env, &case.patterns);
        let expected_resolved: BTreeMap<String, String> = named
            .expected_resolved
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        assert_eq!(
            resolved_matching(&expected_inclusions, &expected_exclusions),
            expected_resolved,
            "{}: oracle expectation",
            named.label
        );
        check_case(&case).unwrap_or_else(|failure| panic!("{}: {failure}", named.label));
    }
}

#[test]
fn simple_case_folding_matches_unicode_rules() {
    assert!(simple_case_fold_equal('a', 'A'));
    assert!(simple_case_fold_equal('é', 'É'));
    assert!(simple_case_fold_equal('S', 'ſ'));
    assert!(simple_case_fold_equal('s', 'ſ'));
    assert!(simple_case_fold_equal('K', 'K'));
    assert!(simple_case_fold_equal('k', 'K'));
    assert!(simple_case_fold_equal('ϑ', 'ϴ'));
    assert!(!simple_case_fold_equal('I', '\u{0131}'));
    assert!(!simple_case_fold_equal('i', '\u{0131}'));
    assert!(!simple_case_fold_equal('a', 'b'));
}

fn proptest_config(cases: u32) -> ProptestConfig {
    contextualize_config(ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    })
}

proptest! {
    #![proptest_config(proptest_config(DEFAULT_GENERATED_CASES))]

    #[test]
    fn generated_cases_match_independent_matching(case in case_strategy()) {
        check_generated_case(&case)?;
    }
}

proptest! {
    #![proptest_config(proptest_config(EXTENDED_GENERATED_CASES))]

    #[test]
    #[ignore = "extended generated exploration; run with --ignored"]
    fn extended_generated_env_selection(case in case_strategy()) {
        check_generated_case(&case)?;
    }
}
