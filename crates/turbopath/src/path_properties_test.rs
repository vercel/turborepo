use std::path::{MAIN_SEPARATOR_STR, Path};

use proptest::prelude::*;

use crate::{
    AbsoluteSystemPathBuf, AnchoredSystemPathBuf, RelativeUnixPath, RelativeUnixPathBuf,
    RelativeUnixPathBufTestExt,
};

#[cfg(windows)]
const ROOT: &str = "C:\\";
#[cfg(not(windows))]
const ROOT: &str = "/";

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
            // Feed the normalized unix representation back in to check idempotence
            // across platforms (`from_system_path` rejects `\` on Windows).
            let normalized = anchored.to_unix();
            let again =
                AnchoredSystemPathBuf::from_system_path(Path::new(normalized.as_str())).unwrap();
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

const GENERATED_SEGMENTS: &[&str] = &["a", "b", "foo", "..", "é"];

fn owned_segments(segments: &'static [&'static str]) -> impl Strategy<Value = String> {
    prop::sample::select(segments.to_vec()).prop_map(|segment| segment.to_owned())
}

proptest! {
    #[test]
    fn generated_paths_keep_round_trips_under_long_sequences(
        base in prop::collection::vec(owned_segments(GENERATED_SEGMENTS), 0..4),
        anchored in prop::collection::vec(owned_segments(GENERATED_SEGMENTS), 0..6),
    ) {
        let base_raw = format!("{ROOT}{}", base.join(MAIN_SEPARATOR_STR));
        let anchored_raw = anchored.join(MAIN_SEPARATOR_STR);
        let base = AbsoluteSystemPathBuf::new(base_raw.as_str())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let anchored = AnchoredSystemPathBuf::try_from(anchored_raw.as_str())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let resolved = base.resolve(&anchored);
        let round_trip = base
            .anchor(&resolved)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            &round_trip,
            &anchored,
            "base={:?} anchored={:?} round_trip={:?}",
            base_raw,
            anchored_raw,
            round_trip
        );
        let unix = anchored.to_unix();
        prop_assert_eq!(
            &unix.to_anchored_system_path_buf(),
            &anchored,
            "anchored={:?} unix={}",
            anchored_raw,
            unix.as_str()
        );
    }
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
