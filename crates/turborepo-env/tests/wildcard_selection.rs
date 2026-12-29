#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;

use turborepo_env::{CompiledWildcards, EnvironmentVariableMap, WildcardMapCache, WildcardMaps};

const DEFAULT_GENERATED_CASES: usize = 64;
const EXTENDED_GENERATED_CASES: usize = 2_000;
const MAX_CASES: usize = 100_000;
const BASE_SEED: u64 = 0x0E4F_2C0D_E5EE_D001;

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
    "A\nB",
    "A\rB",
    "SHELL",
    "shell",
    "foo",
    "UNRELATED",
    "ZZZ_UNRELATED",
];

const PATTERN_BASES: &[&str] = &[
    "FOO",
    "FOOD",
    "FOO_BAR",
    "BAR",
    "BA",
    "!BANG",
    "!BANG_",
    "!!BANG",
    "A",
    "AB",
    "A\\B",
    "A.B+$^[]{}?",
    "ProgramFiles(",
    "é",
    "é東京",
    "SHELL",
    "shell",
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

fn chars_equal(left: char, right: char) -> bool {
    left == right || (cfg!(windows) && left.eq_ignore_ascii_case(&right))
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

fn shrink_case(mut case: Case, check: &impl Fn(&Case) -> Result<(), String>) -> (Case, String) {
    loop {
        let message = check(&case).err().unwrap_or_else(|| {
            panic!("shrink_case called on a passing case: {case:#?}");
        });
        let mut improved = false;
        for index in 0..case.patterns.len() {
            let mut candidate = case.clone();
            candidate.patterns.remove(index);
            if check(&candidate).is_err() {
                case = candidate;
                improved = true;
                break;
            }
        }
        if improved {
            continue;
        }
        for index in 0..case.env.len() {
            let mut candidate = case.clone();
            candidate.env.remove(index);
            if check(&candidate).is_err() {
                case = candidate;
                improved = true;
                break;
            }
        }
        if !improved {
            return (case, message);
        }
    }
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() % bound as u64) as usize
        }
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.next_u64() % denominator < numerator
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn generate_pattern(rng: &mut Rng) -> String {
    if rng.chance(1, 3) {
        return (*rng.pick(WEIRD_PATTERNS)).to_string();
    }
    let base = *rng.pick(PATTERN_BASES);
    let suffix = *rng.pick(PATTERN_SUFFIXES);
    let body = match rng.below(7) {
        0 => base.to_string(),
        1 => format!("{base}*"),
        2 => format!("{base}*{suffix}"),
        3 => format!("{base}{suffix}"),
        4 => format!("\\!{base}{suffix}"),
        5 => format!("{base}\\*{suffix}"),
        _ => format!("{}*{suffix}", base.replace('*', "\\*")),
    };
    if rng.chance(1, 3) {
        format!("!{body}")
    } else {
        body
    }
}

fn generate_case(seed: u64) -> Case {
    let mut rng = Rng::new(seed);
    let env_count = rng.below(7);
    let mut env = Vec::new();
    for _ in 0..env_count {
        let name = (*rng.pick(CANDIDATE_NAMES)).to_string();
        if env.iter().any(|(existing, _)| existing == &name) {
            continue;
        }
        let value = (*rng.pick(GENERATED_VALUES)).to_string();
        env.push((name, value));
    }
    if rng.chance(1, 2) {
        let name = format!("EXTRA_{}", rng.below(4));
        if !env.iter().any(|(existing, _)| existing == &name) {
            let value = (*rng.pick(GENERATED_VALUES)).to_string();
            env.push((name, value));
        }
    }
    env.sort();
    let pattern_count = rng.below(6);
    let patterns = (0..pattern_count)
        .map(|_| generate_pattern(&mut rng))
        .collect();
    Case { env, patterns }
}

#[allow(clippy::disallowed_methods)]
fn configured_seed() -> Option<u64> {
    std::env::var("TURBO_ENV_SEED")
        .ok()
        .map(|value| value.parse().expect("TURBO_ENV_SEED must be an integer"))
}

#[allow(clippy::disallowed_methods)]
fn configured_cases(default: usize) -> usize {
    std::env::var("TURBO_ENV_CASES")
        .ok()
        .map(|value| {
            value
                .parse::<usize>()
                .expect("TURBO_ENV_CASES must be a positive integer")
        })
        .filter(|&count| count > 0)
        .unwrap_or(default)
        .min(MAX_CASES)
}

fn run_generated_cases(cases: usize) {
    let seeds: Vec<u64> = if let Some(seed) = configured_seed() {
        vec![seed]
    } else {
        (0..cases)
            .map(|index| BASE_SEED.wrapping_add((index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)))
            .collect()
    };
    for seed in seeds {
        let case = generate_case(seed);
        if let Err(failure) = check_case(&case) {
            let (minimized, minimized_failure) = shrink_case(case, &check_case);
            panic!(
                "wildcard selection invariant failed for seed {seed} (replay with \
                 TURBO_ENV_SEED={seed}):\n{failure}\nminimized \
                 failure:\n{minimized_failure}\nminimized case: {minimized:#?}"
            );
        }
    }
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
            ],
            patterns: &["\\!BANG*", "!!BANG_MORE", "FOO\\*", "A\\*B", "A\\B"],
            expected_resolved: &[("!BANG", "a"), ("A*B", "f"), ("A\\B", "g"), ("FOO*", "e")],
        },
        NamedCase {
            label: "newline wildcard boundary and overlapping exclusions",
            env: &[
                ("FOO", "a"),
                ("FOO\n", "b"),
                ("FOO\r", "c"),
                ("FOOé東京", "d"),
            ],
            patterns: &["FOO*", "!FOO\r", "FOO\r"],
            expected_resolved: &[("FOO", "a"), ("FOOé東京", "d")],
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
fn generated_cases_match_independent_matching() {
    run_generated_cases(configured_cases(DEFAULT_GENERATED_CASES));
}

#[test]
#[ignore = "extended generated exploration; run with --ignored"]
fn extended_generated_env_selection() {
    run_generated_cases(configured_cases(EXTENDED_GENERATED_CASES));
}
