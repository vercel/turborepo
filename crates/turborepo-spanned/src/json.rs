//! JSON deserialization helpers that guard against panics in biome.
//!
//! `biome_deserialize::json::deserialize_from_json_str` runs deserialization
//! even when the source failed to parse. On malformed input containing an
//! unterminated string literal (e.g. a dangling `"` at the end of a line or
//! file), deserialization panics inside `biome_json_syntax::inner_string_text`
//! with `assertion failed: start <= end`. No published biome release fixes
//! this, so we check for parse errors *before* deserializing and surface them
//! as diagnostics instead.

use biome_deserialize::{Deserializable, json::deserialize_from_json_ast};
use biome_diagnostics::Error;
use biome_json_parser::{JsonParserOptions, parse_json};

use crate::MAX_PARSE_DIAGNOSTICS;

/// A replacement for `biome_deserialize::json::deserialize_from_json_str`
/// that reports parse errors rather than attempting to deserialize a broken
/// syntax tree (which can panic, see module docs).
///
/// Returned diagnostics do not carry per-diagnostic owned copies of `source`
/// and are capped at `MAX_PARSE_DIAGNOSTICS + 1` so callers can detect
/// truncation and attach a single shared source buffer via
/// [`crate::ParseDiagnostic::from_biome_diagnostics`].
pub fn deserialize_from_json_str<Output: Deserializable>(
    source: &str,
    options: JsonParserOptions,
    name: &str,
) -> (Option<Output>, Vec<Error>) {
    let parse = parse_json(source, options);
    if parse.has_errors() {
        let diagnostics = parse
            .into_diagnostics()
            .into_iter()
            .take(MAX_PARSE_DIAGNOSTICS + 1)
            .map(Error::from)
            .collect();
        return (None, diagnostics);
    }
    #[allow(clippy::disallowed_methods)]
    let (deserialized, mut diagnostics) =
        deserialize_from_json_ast::<Output>(&parse.tree(), name).consume();
    diagnostics.truncate(MAX_PARSE_DIAGNOSTICS + 1);
    (deserialized, diagnostics)
}

#[cfg(test)]
mod tests {
    use std::{ops::Range, sync::Arc};

    use biome_deserialize_macros::Deserializable;
    use miette::{Diagnostic as _, SourceCode as _};
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence, TestRunner},
    };

    use super::*;
    use crate::{ParseDiagnostic, Spanned};

    #[derive(Debug, Default, Deserializable, PartialEq, Eq)]
    struct TestConfig {
        name: Option<String>,
    }

    #[derive(Debug, Default, Deserializable, PartialEq, Eq)]
    struct SpannedConfig {
        prefix: Option<Spanned<String>>,
        name: Option<Spanned<String>>,
        enabled: Option<Spanned<bool>>,
        items: Option<Spanned<Vec<Spanned<String>>>>,
    }

    fn proptest_config(cases: u32) -> ProptestConfig {
        ProptestConfig {
            cases,
            failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
                "proptest-regressions",
            ))),
            ..ProptestConfig::default()
        }
    }

    fn line_ending_strategy() -> impl Strategy<Value = &'static str> {
        prop_oneof![Just("\n"), Just("\r\n")]
    }

    fn comment_strategy() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            Just(""),
            Just("// ascii comment"),
            Just("// café 日本語 🚀 𝄞"),
            Just("/* block café 日本語 🚀 */"),
            Just("/* multi\r\n * 日本語 🚀\r\n */"),
        ]
    }

    fn raw_json_string_piece() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            Just(""),
            Just("turbo"),
            Just("pkg/app"),
            Just("café"),
            Just("日本語"),
            Just("€"),
            Just("🚀"),
            Just("𝄞"),
            Just(r#"\""#),
            Just(r"\\"),
            Just(r"\n"),
            Just(r"\r\n"),
            Just(r"\t"),
            Just(r"\u00e9"),
            Just(r"\uD83D\uDE00"),
        ]
    }

    fn raw_json_string_inner() -> impl Strategy<Value = String> {
        prop::collection::vec(raw_json_string_piece(), 0..6).prop_map(|parts| parts.concat())
    }

    fn push_recorded(buf: &mut String, text: &str) -> Range<usize> {
        let start = buf.len();
        buf.push_str(text);
        start..buf.len()
    }

    fn assert_spanned_matches_token<T>(
        spanned: &Spanned<T>,
        source: &str,
        expected_range: Range<usize>,
        expected_token: &str,
    ) -> Result<(), TestCaseError> {
        prop_assert_eq!(spanned.range.as_ref(), Some(&expected_range));
        prop_assert!(source.is_char_boundary(expected_range.start));
        prop_assert!(source.is_char_boundary(expected_range.end));
        prop_assert_eq!(&source[expected_range.clone()], expected_token);

        let shared: Arc<str> = Arc::from(source);
        let with_meta = spanned
            .as_ref()
            .with_path(Arc::from("turbo.json"))
            .with_text(Arc::clone(&shared));

        let (span_owned, text_owned) = with_meta.span_and_text("default.json");
        let (span_shared, text_shared) = with_meta.span_and_shared_text("default.json");
        prop_assert_eq!(span_owned, span_shared);
        let span = span_shared.expect("spanned value with range and text must yield SourceSpan");
        prop_assert_eq!(span.offset(), expected_range.start);
        prop_assert_eq!(span.len(), expected_range.len());

        let owned_contents = text_owned.read_span(&span, 0, 0).unwrap();
        let shared_contents = text_shared.read_span(&span, 0, 0).unwrap();
        prop_assert_eq!(owned_contents.data(), expected_token.as_bytes());
        prop_assert_eq!(shared_contents.data(), expected_token.as_bytes());
        Ok(())
    }

    #[derive(Debug, Clone)]
    struct ValidJsonCase {
        nl: &'static str,
        leading_comment: &'static str,
        mid_comment: &'static str,
        prefix_inner: String,
        name_inner: String,
        enabled: bool,
        item_inners: Vec<String>,
        trailing_comma: bool,
    }

    fn valid_json_case(max_items: usize) -> impl Strategy<Value = ValidJsonCase> {
        (
            line_ending_strategy(),
            comment_strategy(),
            comment_strategy(),
            raw_json_string_inner(),
            raw_json_string_inner(),
            any::<bool>(),
            prop::collection::vec(raw_json_string_inner(), 0..max_items),
            any::<bool>(),
        )
            .prop_map(
                |(
                    nl,
                    leading_comment,
                    mid_comment,
                    prefix_inner,
                    name_inner,
                    enabled,
                    item_inners,
                    trailing_comma,
                )| ValidJsonCase {
                    nl,
                    leading_comment,
                    mid_comment,
                    prefix_inner,
                    name_inner,
                    enabled,
                    item_inners,
                    trailing_comma,
                },
            )
    }

    fn assert_valid_spanned_offsets(case: &ValidJsonCase) -> Result<(), TestCaseError> {
        let mut source = String::new();
        if !case.leading_comment.is_empty() {
            source.push_str(case.leading_comment);
            source.push_str(case.nl);
        }
        source.push('{');
        source.push_str(case.nl);

        source.push_str("  \"prefix\": ");
        let prefix_token = format!("\"{}\"", case.prefix_inner);
        let prefix_range = push_recorded(&mut source, &prefix_token);
        source.push(',');
        source.push_str(case.nl);

        if !case.mid_comment.is_empty() {
            source.push_str("  ");
            source.push_str(case.mid_comment);
            source.push_str(case.nl);
        }

        source.push_str("  \"name\": ");
        let name_token = format!("\"{}\"", case.name_inner);
        let name_range = push_recorded(&mut source, &name_token);
        source.push(',');
        source.push_str(case.nl);

        source.push_str("  \"enabled\": ");
        let enabled_token = if case.enabled { "true" } else { "false" };
        let enabled_range = push_recorded(&mut source, enabled_token);
        source.push(',');
        source.push_str(case.nl);

        source.push_str("  \"items\": ");
        let items_start = source.len();
        source.push('[');
        let mut expected_items = Vec::with_capacity(case.item_inners.len());
        for (idx, item_inner) in case.item_inners.iter().enumerate() {
            if idx > 0 {
                source.push(',');
            }
            source.push_str(case.nl);
            source.push_str("    ");
            let token = format!("\"{item_inner}\"");
            let range = push_recorded(&mut source, &token);
            expected_items.push((range, token));
        }
        if case.trailing_comma && !case.item_inners.is_empty() {
            source.push(',');
        }
        source.push_str(case.nl);
        source.push_str("  ]");
        let items_range = items_start..source.len();
        if case.trailing_comma {
            source.push(',');
        }
        source.push_str(case.nl);
        source.push('}');
        source.push_str(case.nl);

        let options = JsonParserOptions::default()
            .with_allow_comments()
            .with_allow_trailing_commas();
        let (config, diagnostics) =
            deserialize_from_json_str::<SpannedConfig>(&source, options, "turbo.json");
        prop_assert!(
            diagnostics.is_empty(),
            "expected no diagnostics for valid JSONC:\n{source}\ngot: {diagnostics:?}"
        );
        let config = config.expect("valid JSONC must deserialize");

        assert_spanned_matches_token(
            config.prefix.as_ref().unwrap(),
            &source,
            prefix_range,
            &prefix_token,
        )?;
        assert_spanned_matches_token(
            config.name.as_ref().unwrap(),
            &source,
            name_range,
            &name_token,
        )?;
        assert_spanned_matches_token(
            config.enabled.as_ref().unwrap(),
            &source,
            enabled_range,
            enabled_token,
        )?;

        let items = config.items.as_ref().unwrap();
        let expected_items_token = &source[items_range.clone()];
        assert_spanned_matches_token(items, &source, items_range, expected_items_token)?;
        prop_assert_eq!(items.value.len(), expected_items.len());
        for (item, (range, token)) in items.value.iter().zip(expected_items) {
            assert_spanned_matches_token(item, &source, range, &token)?;
        }

        // Biome keeps raw string text in Spanned<String> (unescaping belongs to
        // turborepo-unescape), so inner text matches the generated raw inner.
        prop_assert_eq!(
            config.name.as_ref().unwrap().as_str(),
            case.name_inner.as_str()
        );
        prop_assert_eq!(config.enabled.as_ref().unwrap().value, case.enabled);
        Ok(())
    }

    #[derive(Debug, Clone)]
    enum SemanticErrorKind {
        WrongTypeForName(&'static str),
        WrongTypeForEnabled(&'static str),
        UnknownKey(String),
    }

    fn semantic_error_kind() -> impl Strategy<Value = SemanticErrorKind> {
        prop_oneof![
            prop_oneof![
                Just("123"),
                Just("true"),
                Just("false"),
                Just("null"),
                Just("[]"),
                Just("{}"),
            ]
            .prop_map(SemanticErrorKind::WrongTypeForName),
            prop_oneof![Just("\"café🚀\""), Just("42"), Just("[]")]
                .prop_map(SemanticErrorKind::WrongTypeForEnabled),
            raw_json_string_inner()
                .prop_filter("must not collide with known keys", |k| {
                    !matches!(k.as_str(), "prefix" | "name" | "enabled" | "items")
                })
                .prop_map(|k| SemanticErrorKind::UnknownKey(format!("u_{k}"))),
        ]
    }

    fn assert_semantic_diagnostic_slices_offending_token(
        nl: &str,
        comment: &str,
        prefix_inner: &str,
        error_kind: &SemanticErrorKind,
    ) -> Result<(), TestCaseError> {
        let mut source = String::new();
        if !comment.is_empty() {
            source.push_str(comment);
            source.push_str(nl);
        }
        source.push('{');
        source.push_str(nl);
        source.push_str("  \"prefix\": \"");
        source.push_str(prefix_inner);
        source.push_str("\",");
        source.push_str(nl);

        let (expected_range, expected_token) = match error_kind {
            SemanticErrorKind::WrongTypeForName(bad_token) => {
                source.push_str("  \"name\": ");
                let range = push_recorded(&mut source, bad_token);
                (range, (*bad_token).to_owned())
            }
            SemanticErrorKind::WrongTypeForEnabled(bad_token) => {
                source.push_str("  \"enabled\": ");
                let range = push_recorded(&mut source, bad_token);
                (range, (*bad_token).to_owned())
            }
            SemanticErrorKind::UnknownKey(key_inner) => {
                source.push_str("  ");
                let key_token = format!("\"{key_inner}\"");
                let range = push_recorded(&mut source, &key_token);
                source.push_str(": \"ignored\"");
                (range, key_token)
            }
        };
        source.push_str(nl);
        source.push('}');
        source.push_str(nl);

        let options = JsonParserOptions::default().with_allow_comments();
        let (_, biome_diags) =
            deserialize_from_json_str::<SpannedConfig>(&source, options, "turbo.json");
        let parse_diags =
            ParseDiagnostic::from_biome_diagnostics(biome_diags, "turbo.json", &source);
        prop_assert!(
            !parse_diags.is_empty(),
            "expected semantic diagnostic for:\n{source}"
        );

        let diag = &parse_diags[0];
        prop_assert!(!diag.to_string().is_empty());
        let labels: Vec<_> = diag
            .labels()
            .expect("semantic diagnostic must expose miette label")
            .collect();
        prop_assert_eq!(labels.len(), 1);
        let span = labels[0].inner();
        let start = span.offset();
        let end = start + span.len();
        prop_assert_eq!(start..end, expected_range);
        prop_assert!(source.is_char_boundary(start));
        prop_assert!(source.is_char_boundary(end));
        prop_assert_eq!(&source[start..end], expected_token.as_str());

        let rendered_slice = diag
            .source_code()
            .expect("diagnostic must carry source code")
            .read_span(span, 0, 0)
            .expect("miette must read diagnostic span from original source");
        prop_assert_eq!(rendered_slice.data(), expected_token.as_bytes());
        Ok(())
    }

    proptest! {
        #![proptest_config(proptest_config(48))]

        #[test]
        fn proptest_spanned_ranges_slice_original_json_tokens(
            case in valid_json_case(4),
        ) {
            assert_valid_spanned_offsets(&case)?;
        }

        #[test]
        fn proptest_semantic_diagnostics_slice_offending_json_tokens(
            nl in line_ending_strategy(),
            comment in comment_strategy(),
            prefix_inner in raw_json_string_inner(),
            error_kind in semantic_error_kind(),
        ) {
            assert_semantic_diagnostic_slices_offending_token(
                nl,
                comment,
                &prefix_inner,
                &error_kind,
            )?;
        }
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn extended_json_span_exploration() {
        let mut runner = TestRunner::new(proptest_config(256));
        runner
            .run(&valid_json_case(6), |case| {
                assert_valid_spanned_offsets(&case)
            })
            .unwrap();

        let mut semantic_runner = TestRunner::new(proptest_config(256));
        semantic_runner
            .run(
                &(
                    line_ending_strategy(),
                    comment_strategy(),
                    raw_json_string_inner(),
                    semantic_error_kind(),
                ),
                |(nl, comment, prefix_inner, error_kind)| {
                    assert_semantic_diagnostic_slices_offending_token(
                        nl,
                        comment,
                        &prefix_inner,
                        &error_kind,
                    )
                },
            )
            .unwrap();
    }

    #[test]
    fn test_syntax_error_diagnostics_slice_original_tokens_across_utf8_and_crlf() {
        // Invalid escape inside a string preceded by CRLF and multi-byte UTF-8.
        let invalid_escape_source = "// 日本語 🚀\r\n{\r\n  \"name\": \"café\\q🚀\"\r\n}\r\n";
        let string_token = "\"café\\q🚀\"";
        let string_start = invalid_escape_source.find(string_token).unwrap();
        let string_end = string_start + string_token.len();
        let escape_start = invalid_escape_source.find("\\q").unwrap();
        let escape_end = escape_start + "\\q".len();
        let (config, diags) = deserialize_from_json_str::<SpannedConfig>(
            invalid_escape_source,
            JsonParserOptions::default().with_allow_comments(),
            "turbo.json",
        );
        assert_eq!(config, None);
        let parse_diags =
            ParseDiagnostic::from_biome_diagnostics(diags, "turbo.json", invalid_escape_source);
        assert!(!parse_diags.is_empty());
        let slices: Vec<(Range<usize>, &str)> = parse_diags
            .iter()
            .filter_map(|diag| diag.labels().and_then(|mut iter| iter.next()))
            .map(|label| {
                let span = label.inner();
                let range = span.offset()..span.offset() + span.len();
                assert!(invalid_escape_source.is_char_boundary(range.start));
                assert!(invalid_escape_source.is_char_boundary(range.end));
                (range.clone(), &invalid_escape_source[range])
            })
            .collect();
        assert!(
            slices.contains(&(escape_start..escape_end, "\\q")),
            "expected a diagnostic slicing the invalid escape \\q, got {slices:?}"
        );
        assert!(
            slices
                .iter()
                .all(|(range, _)| { range.start >= string_start && range.end <= string_end }),
            "all spans should point inside the offending string literal, got {slices:?}"
        );

        // Unquoted identifier preceded by CRLF, escapes, and 4-byte UTF-8.
        let unquoted_source = "{\r\n  \"prefix\": \"日本語\\n🚀\",\r\n  \"name\": nope\r\n}\r\n";
        let nope_start = unquoted_source.find("nope").unwrap();
        let nope_end = nope_start + "nope".len();
        let (config, diags) = deserialize_from_json_str::<SpannedConfig>(
            unquoted_source,
            JsonParserOptions::default(),
            "turbo.json",
        );
        assert_eq!(config, None);
        let parse_diags =
            ParseDiagnostic::from_biome_diagnostics(diags, "turbo.json", unquoted_source);
        assert!(!parse_diags.is_empty());
        let label = parse_diags[0]
            .labels()
            .and_then(|mut iter| iter.next())
            .expect("syntax error diagnostic must carry a source span");
        let span = label.inner();
        assert_eq!(
            span.offset()..span.offset() + span.len(),
            nope_start..nope_end
        );
        assert_eq!(
            &unquoted_source[span.offset()..span.offset() + span.len()],
            "nope"
        );
    }

    #[test]
    fn test_valid_json_deserializes() {
        let (config, diagnostics) = deserialize_from_json_str::<TestConfig>(
            r#"{"name": "turbo"}"#,
            JsonParserOptions::default(),
            "test.json",
        );
        assert_eq!(diagnostics.len(), 0);
        assert_eq!(
            config,
            Some(TestConfig {
                name: Some("turbo".to_owned())
            })
        );
    }

    // Regression tests for https://github.com/vercel/turborepo/issues/13197
    // Unterminated string literals used to panic inside biome instead of
    // producing parse errors.
    #[test_case::test_case("\""; "lone quote")]
    #[test_case::test_case("{\"name\": \""; "quote at eof")]
    #[test_case::test_case("{\"name\": \"\n}"; "quote before newline")]
    #[test_case::test_case("{\"name\": [\""; "quote in array")]
    #[test_case::test_case("{\r\n  \"name\": \"日本語\\n🚀\r\n}"; "utf8 escaped quote before crlf")]
    fn test_unterminated_string_reports_error(source: &str) {
        let (config, diagnostics) = deserialize_from_json_str::<TestConfig>(
            source,
            JsonParserOptions::default(),
            "test.json",
        );
        assert_eq!(config, None);
        assert!(!diagnostics.is_empty());

        let parse_diags = ParseDiagnostic::from_biome_diagnostics(diagnostics, "test.json", source);
        assert!(!parse_diags.is_empty());
        for diag in &parse_diags {
            assert!(!diag.to_string().is_empty());
            if let Some(labels) = diag.labels() {
                for label in labels {
                    let span = label.inner();
                    let start = span.offset();
                    let end = start + span.len();
                    assert!(end <= source.len());
                    assert!(source.is_char_boundary(start));
                    assert!(source.is_char_boundary(end));
                    diag.source_code()
                        .unwrap()
                        .read_span(span, 0, 0)
                        .expect("miette must read unterminated-string span cleanly");
                }
            }
        }
    }

    #[test]
    fn test_diagnostics_omit_owned_source_and_are_bounded() {
        let many_unknown_keys: String = (0..200)
            .map(|i| format!(r#""k{i}": 1"#))
            .collect::<Vec<_>>()
            .join(",");
        let json = format!("{{{many_unknown_keys}}}");
        let (_, diagnostics) = deserialize_from_json_str::<TestConfig>(
            &json,
            JsonParserOptions::default(),
            "test.json",
        );
        assert_eq!(diagnostics.len(), MAX_PARSE_DIAGNOSTICS + 1);
        for d in &diagnostics {
            assert!(
                d.location().source_code.is_none(),
                "deserialize_from_json_str must not clone source text onto each diagnostic"
            );
        }

        let many_syntax_errors = format!("{{{}}}", ":".repeat(200));
        let (config, syntax_diagnostics) = deserialize_from_json_str::<TestConfig>(
            &many_syntax_errors,
            JsonParserOptions::default(),
            "test.json",
        );
        assert_eq!(config, None);
        assert!(syntax_diagnostics.len() <= MAX_PARSE_DIAGNOSTICS + 1);
        assert!(!syntax_diagnostics.is_empty());
        for d in &syntax_diagnostics {
            assert!(
                d.location().source_code.is_none(),
                "parse error diagnostics must not clone source text onto each diagnostic"
            );
        }
    }
}
