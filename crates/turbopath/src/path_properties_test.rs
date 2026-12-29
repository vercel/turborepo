use std::{
    fmt::Debug,
    path::{MAIN_SEPARATOR_STR, Path},
};

use crate::{
    AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPath, RelativeUnixPathBuf,
    RelativeUnixPathBufTestExt,
};

#[cfg(windows)]
const ROOT: &str = "C:\\";
#[cfg(not(windows))]
const ROOT: &str = "/";

const DEFAULT_SEED: u64 = 0x9e37_79b9_7f4a_7c15;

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
    let seed = std::env::var("TURBO_PATH_TEST_SEED")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_SEED);
    let cases = std::env::var("TURBO_PATH_TEST_CASES")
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

fn split_raw(raw: &str) -> impl Iterator<Item = &str> {
    let windows = cfg!(windows);
    raw.split(move |c| c == '/' || (windows && c == '\\'))
}

fn reference_clean_relative(raw: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for segment in split_raw(raw) {
        match segment {
            "" | "." => {}
            ".." => {
                if stack.last().is_some_and(|last| *last != "..") {
                    stack.pop();
                } else {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        ".".to_owned()
    } else {
        stack.join(MAIN_SEPARATOR_STR)
    }
}

fn reference_clean_absolute(segments: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for segment in split_raw(segments) {
        match segment {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    format!("{ROOT}{}", stack.join(MAIN_SEPARATOR_STR))
}

fn reference_collapse_absolute(segments: &str) -> Option<String> {
    let mut stack: Vec<&str> = Vec::new();
    for segment in split_raw(segments) {
        match segment {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other),
        }
    }
    Some(format!("{ROOT}{}", stack.join(MAIN_SEPARATOR_STR)))
}

#[test]
fn anchored_clean_matches_reference_and_is_idempotent() {
    let alphabet = ["a", "b", "foo", ".", "..", ""];
    let mut checked = 0;
    for segments in token_sequences(&alphabet, 4) {
        if segments.first() == Some(&"") {
            continue;
        }
        let raw = segments.join("/");
        let path = AnchoredSystemPathBuf::try_from(raw.as_str()).unwrap();
        let cleaned = path.clean();
        let expected = reference_clean_relative(&raw);
        assert_eq!(cleaned.as_str(), expected, "raw={raw:?}");
        assert_eq!(cleaned.clean(), cleaned, "raw={raw:?}");
        checked += 1;
    }
    assert!(checked > 1000, "checked={checked}");
}

#[test]
fn absolute_clean_and_collapse_match_reference_and_are_idempotent() {
    let alphabet = ["a", "b", ".", "..", ""];
    let mut checked = 0;
    for segments in token_sequences(&alphabet, 4) {
        let segments = segments.join("/");
        let raw = format!("{ROOT}{segments}");
        let path = AbsoluteSystemPathBuf::new(raw.as_str()).unwrap();
        let cleaned = path.clean().unwrap();
        assert_eq!(
            cleaned.as_str(),
            reference_clean_absolute(&segments),
            "raw={raw:?}"
        );
        assert_eq!(cleaned.clean().unwrap(), cleaned, "raw={raw:?}");
        if let Some(expected) = reference_collapse_absolute(&segments) {
            let collapsed = path.collapse();
            assert_eq!(collapsed.as_str(), expected, "raw={raw:?}");
            assert_eq!(collapsed.collapse(), collapsed, "raw={raw:?}");
        }
        checked += 1;
    }
    assert!(checked > 700, "checked={checked}");
}

#[test]
fn anchor_and_resolve_round_trip() {
    let base_segments = token_sequences(&["a", "b", "pkg"], 2);
    let anchored_segments = token_sequences(&["a", "b", "foo", ".."], 3);
    for base in &base_segments {
        let base_raw = format!("{ROOT}{}", base.join(MAIN_SEPARATOR_STR));
        let base = AbsoluteSystemPathBuf::new(base_raw.as_str()).unwrap();
        for anchored in &anchored_segments {
            let anchored_raw = anchored.join(MAIN_SEPARATOR_STR);
            let anchored = AnchoredSystemPathBuf::try_from(anchored_raw.as_str()).unwrap();
            let resolved = base.resolve(&anchored);
            let round_trip = base.anchor(&resolved).unwrap();
            assert_eq!(
                round_trip, anchored,
                "base={base_raw:?} anchored={anchored_raw:?}"
            );
        }
    }
}

#[test]
fn relative_path_between_resolves_to_target_and_matches_anchor() {
    let paths = token_sequences(&["a", "b", "c"], 3);
    for start in &paths {
        let start_raw = format!("{ROOT}{}", start.join(MAIN_SEPARATOR_STR));
        let start_abs = AbsoluteSystemPathBuf::new(start_raw.as_str()).unwrap();
        for end in &paths {
            let end_raw = format!("{ROOT}{}", end.join(MAIN_SEPARATOR_STR));
            let end_abs = AbsoluteSystemPathBuf::new(end_raw.as_str()).unwrap();
            let relative = AnchoredSystemPathBuf::relative_path_between(&start_abs, &end_abs);
            assert_eq!(
                start_abs.resolve(&relative).clean().unwrap(),
                end_abs,
                "start={start_raw:?} end={end_raw:?}"
            );
            assert_eq!(
                relative.clean(),
                relative,
                "start={start_raw:?} end={end_raw:?}"
            );
            if end.starts_with(start) {
                if end == start {
                    assert_eq!(relative.as_str(), ".");
                } else {
                    assert_eq!(
                        start_abs.anchor(&end_abs).unwrap(),
                        relative,
                        "start={start_raw:?} end={end_raw:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn unix_path_round_trips() {
    let alphabet = ["a", "b", "foo", "é", ".", "..", ""];
    for segments in token_sequences(&alphabet, 3) {
        if segments.first() == Some(&"") {
            continue;
        }
        let system_raw = segments.join(MAIN_SEPARATOR_STR);
        let anchored = AnchoredSystemPathBuf::try_from(system_raw.as_str()).unwrap();
        let unix = anchored.to_unix();
        assert_eq!(
            unix.to_anchored_system_path_buf(),
            anchored,
            "system_raw={system_raw:?}"
        );

        let unix_raw = segments.join("/");
        let from_unix = RelativeUnixPathBuf::new(unix_raw.as_str()).unwrap();
        let anchored_from_unix = from_unix.to_anchored_system_path_buf();
        assert_eq!(
            anchored_from_unix.to_unix(),
            from_unix,
            "unix_raw={unix_raw:?}"
        );
    }
}

#[test]
fn from_system_path_normalizes_supported_relative_paths() {
    let alphabet = ["a", "b", "foo", "x.y", "é"];
    let mut checked = 0;
    for segments in token_sequences(&alphabet, 3) {
        if segments.is_empty() {
            continue;
        }
        let base = segments.join("/");
        for suffix in ["", "/"] {
            let input = format!("{base}{suffix}");
            let anchored = AnchoredSystemPathBuf::from_system_path(Path::new(&input))
                .unwrap_or_else(|err| {
                    panic!("input={input:?} should be accepted: {err}");
                });
            let expected: String = if cfg!(windows) {
                base.replace('/', std::path::MAIN_SEPARATOR_STR)
            } else {
                base.clone()
            };
            assert_eq!(anchored.as_str(), expected, "input={input:?}");
            assert_eq!(anchored.to_unix().as_str(), base, "input={input:?}");
            let again = AnchoredSystemPathBuf::from_system_path(Path::new(&input)).unwrap();
            assert_eq!(again, anchored, "input={input:?}");
            checked += 1;
        }
    }
    assert!(checked > 100, "checked={checked}");
}

#[test]
fn relative_unix_strip_prefix_round_trips() {
    let paths = token_sequences(&["a", "b", "foo"], 2);
    for prefix in &paths {
        let prefix_buf = RelativeUnixPathBuf::new(prefix.join("/")).unwrap();
        let prefix_ref = RelativeUnixPath::new(prefix_buf.as_str()).unwrap();
        for tail in &paths {
            let tail_buf = RelativeUnixPathBuf::new(tail.join("/")).unwrap();
            let joined = prefix_buf.join(&tail_buf);
            let stripped = joined.strip_prefix(&prefix_buf).unwrap();
            assert_eq!(stripped, tail_buf, "prefix={prefix:?} tail={tail:?}");
            let borrowed = RelativeUnixPath::new(joined.as_str()).unwrap();
            let stripped_ref = borrowed.strip_prefix(prefix_ref).unwrap();
            assert_eq!(
                stripped_ref.as_str(),
                tail_buf.as_str(),
                "prefix={prefix:?} tail={tail:?}"
            );
        }
    }
}

#[test]
fn generated_paths_keep_round_trips_under_long_sequences() {
    let (seed, cases) = settings(256);
    run_cases(
        "path round trips",
        seed,
        cases,
        |rng| {
            let alphabet = ["a", "b", "foo", "..", "é"];
            let base_len = rng.below(4);
            let anchored_len = rng.below(6);
            (
                (0..base_len)
                    .map(|_| alphabet[rng.below(alphabet.len())])
                    .collect::<Vec<_>>(),
                (0..anchored_len)
                    .map(|_| alphabet[rng.below(alphabet.len())])
                    .collect::<Vec<_>>(),
            )
        },
        |(base, anchored)| {
            let base_raw = format!("{ROOT}{}", base.join(MAIN_SEPARATOR_STR));
            let anchored_raw = anchored.join(MAIN_SEPARATOR_STR);
            let base = AbsoluteSystemPathBuf::new(base_raw.as_str()).map_err(|e| e.to_string())?;
            let anchored = AnchoredSystemPathBuf::try_from(anchored_raw.as_str())
                .map_err(|e| e.to_string())?;
            let resolved = base.resolve(&anchored);
            let round_trip = base.anchor(&resolved).map_err(|e| e.to_string())?;
            if round_trip != anchored {
                return Err(format!(
                    "base={base_raw:?} anchored={anchored_raw:?} round_trip={round_trip:?}"
                ));
            }
            let unix = anchored.to_unix();
            if unix.to_anchored_system_path_buf() != anchored {
                return Err(format!("anchored={anchored_raw:?} unix={}", unix.as_str()));
            }
            Ok(())
        },
        |(base, anchored)| {
            let mut out = Vec::new();
            for index in 0..base.len() {
                let mut candidate = base.clone();
                candidate.remove(index);
                out.push((candidate, anchored.clone()));
            }
            for index in 0..anchored.len() {
                let mut candidate = anchored.clone();
                candidate.remove(index);
                out.push((base.clone(), candidate));
            }
            if anchored.last().is_some_and(|last| *last != "a") {
                let mut candidate = anchored.clone();
                *candidate.last_mut().unwrap() = "a";
                out.push((base.clone(), candidate));
            }
            out
        },
    );
}

#[cfg(windows)]
#[test]
fn windows_mixed_separators_are_normalized_and_rounded() {
    let path = AbsoluteSystemPathBuf::new(r"C:\a/b\..\c").unwrap();
    assert_eq!(path.clean().unwrap().as_str(), r"C:\a\c");
    assert_eq!(path.collapse().as_str(), r"C:\a\c");

    let anchored = AnchoredSystemPathBuf::try_from(r"a/b\c").unwrap();
    assert_eq!(anchored.to_unix().as_str(), "a/b/c");
    assert_eq!(
        anchored.to_unix().to_anchored_system_path_buf(),
        AnchoredSystemPathBuf::try_from(r"a\b\c").unwrap()
    );

    let from_system = AnchoredSystemPathBuf::from_system_path(Path::new("a/b/c")).unwrap();
    assert_eq!(from_system.as_str(), r"a\b\c");
    assert!(AnchoredSystemPathBuf::from_system_path(Path::new(r"a\b\c")).is_err());
}

#[cfg(not(windows))]
#[test]
fn unix_backslash_in_a_component_stays_literal() {
    let anchored = AnchoredSystemPathBuf::try_from(r"dir\name/file").unwrap();
    assert_eq!(anchored.to_unix().as_str(), r"dir\name/file");
    assert_eq!(anchored.to_unix().to_anchored_system_path_buf(), anchored);
}
