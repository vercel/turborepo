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

    use super::*;
    use crate::{ParseDiagnostic, Spanned};

    #[derive(Debug, Default, Deserializable, PartialEq, Eq)]
    struct TestConfig {
        name: Option<String>,
    }

    #[derive(Debug, Default, Deserializable, PartialEq, Eq)]
    struct SpannedConfig {
        name: Option<Spanned<String>>,
        enabled: Option<Spanned<bool>>,
        items: Option<Spanned<Vec<Spanned<String>>>>,
    }

    fn assert_original_token<T>(value: &Spanned<T>, source: &str, start: usize, token: &str) {
        let expected = start..start + token.len();
        assert_eq!(value.range.as_ref(), Some(&expected));
        assert_eq!(source.get(expected), Some(token));

        let value = value.as_ref().with_text(Arc::from(source));
        let (owned_span, owned_source) = value.span_and_text("test.json");
        let (shared_span, shared_source) = value.span_and_shared_text("test.json");
        assert_eq!(owned_span, shared_span);
        let span = shared_span.unwrap();
        assert_eq!(span.offset(), start);
        assert_eq!(span.len(), token.len());
        assert_eq!(
            owned_source.read_span(&span, 0, 0).unwrap().data(),
            token.as_bytes()
        );
        assert_eq!(
            shared_source.read_span(&span, 0, 0).unwrap().data(),
            token.as_bytes()
        );
    }

    #[test_case::test_case(r#"{"name": "turbo"}"#, JsonParserOptions::default(), "turbo"; "strict json")]
    #[test_case::test_case(
        "// 日本語 🚀\r\n{\r\n  \"name\": \"café\\n🚀\",\r\n}",
        JsonParserOptions::default().with_allow_comments().with_allow_trailing_commas(),
        r"café\n🚀";
        "jsonc with utf8 escapes and crlf"
    )]
    fn test_deserializes_name_with_original_token_span(
        source: &str,
        options: JsonParserOptions,
        expected_name: &str,
    ) {
        let (config, diagnostics) =
            deserialize_from_json_str::<SpannedConfig>(source, options, "test.json");
        assert!(diagnostics.is_empty());
        let name = config.unwrap().name.unwrap();
        assert_eq!(name.value, expected_name);
        let token = format!("\"{expected_name}\"");
        assert_original_token(&name, source, source.find(&token).unwrap(), &token);
    }

    #[test]
    fn test_nested_spans_after_escaped_utf8_string() {
        let array_token = r#"["日本語\n🚀", "日本語\n🚀"]"#;
        let source = format!("{{\r\n  \"items\": {array_token},\r\n  \"enabled\": true\r\n}}");
        let (config, diagnostics) = deserialize_from_json_str::<SpannedConfig>(
            &source,
            JsonParserOptions::default(),
            "test.json",
        );
        assert!(diagnostics.is_empty());
        let config = config.unwrap();
        let items = config.items.unwrap();
        assert_original_token(
            &items,
            &source,
            source.find(array_token).unwrap(),
            array_token,
        );
        let [first, second] = items.value.as_slice() else {
            panic!("expected two array items");
        };
        let item_token = r#""日本語\n🚀""#;
        assert_original_token(first, &source, source.find(item_token).unwrap(), item_token);
        assert_original_token(
            second,
            &source,
            source.rfind(item_token).unwrap(),
            item_token,
        );
        let enabled = config.enabled.unwrap();
        assert!(enabled.value);
        assert_original_token(&enabled, &source, source.find("true").unwrap(), "true");
    }

    #[test_case::test_case(r#""name": []"#, "[]"; "wrong type for name")]
    #[test_case::test_case(r#""enabled": "café\n🚀""#, r#""café\n🚀""#; "wrong type for enabled")]
    #[test_case::test_case(r#""u_日本語\n🚀": "ignored""#, r#""u_日本語\n🚀""#; "unknown key")]
    fn test_semantic_diagnostic_slices_original_token(member: &str, token: &str) {
        let prefix = "{\r\n  \"items\": [\"日本語\\n🚀\"],\r\n  ";
        let source = format!("{prefix}{member}\r\n}}");
        let start = prefix.len() + member.find(token).unwrap();
        let options = JsonParserOptions::default();
        assert!(!parse_json(&source, options).has_errors());
        let (_, diagnostics) =
            deserialize_from_json_str::<SpannedConfig>(&source, options, "test.json");
        let diagnostics =
            ParseDiagnostic::from_biome_diagnostics(diagnostics, "test.json", &source);
        let [diagnostic] = diagnostics.as_slice() else {
            panic!("expected one semantic diagnostic, got {diagnostics:?}");
        };
        assert!(!diagnostic.to_string().is_empty());
        let mut labels = diagnostic.labels().unwrap();
        let label = labels.next().unwrap();
        assert!(labels.next().is_none());
        let span = label.inner();
        let range = span.offset()..span.offset() + span.len();
        assert_eq!(range, start..start + token.len());
        assert_eq!(source.get(range), Some(token));
        assert_eq!(
            diagnostic
                .source_code()
                .unwrap()
                .read_span(span, 0, 0)
                .unwrap()
                .data(),
            token.as_bytes()
        );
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
