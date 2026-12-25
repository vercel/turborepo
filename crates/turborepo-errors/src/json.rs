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
    // The tree is known to be error-free at this point, so deserializing it
    // directly is safe. This is the one place allowed to call biome's
    // deserialization entry points (see disallowed-methods in clippy.toml).
    #[allow(clippy::disallowed_methods)]
    let (deserialized, mut diagnostics) =
        deserialize_from_json_ast::<Output>(&parse.tree(), name).consume();
    diagnostics.truncate(MAX_PARSE_DIAGNOSTICS + 1);
    (deserialized, diagnostics)
}

#[cfg(test)]
mod tests {
    use biome_deserialize_macros::Deserializable;

    use super::*;

    #[derive(Debug, Default, Deserializable, PartialEq, Eq)]
    struct TestConfig {
        name: Option<String>,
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
    fn test_unterminated_string_reports_error(source: &str) {
        let (config, diagnostics) = deserialize_from_json_str::<TestConfig>(
            source,
            JsonParserOptions::default(),
            "test.json",
        );
        assert_eq!(config, None);
        assert!(!diagnostics.is_empty());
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
