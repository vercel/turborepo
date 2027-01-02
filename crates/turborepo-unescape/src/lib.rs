//! Marker type for biome parsed JSON strings which are not escaped
//! See https://github.com/biomejs/biome/issues/1596 for more information

use std::{
    fmt::{self, Display},
    ops::{Deref, DerefMut},
};

use biome_deserialize::{Deserializable, DeserializableValue, DeserializationDiagnostic};
use schemars::{JsonSchema, r#gen::SchemaGenerator, schema::Schema};

// We're using a newtype here because biome currently doesn't
// handle escapes and we can't override the String deserializer
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
pub struct UnescapedString(String);

impl Display for UnescapedString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for UnescapedString {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl UnescapedString {
    pub fn from_escaped(value: String) -> Result<Self, serde_json::Error> {
        unescape_str(value).map(Self)
    }
}

impl Deref for UnescapedString {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for UnescapedString {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

fn unescape_str(s: String) -> Result<String, serde_json::Error> {
    let wrapped_s = format!("\"{s}\"");

    serde_json::from_str(&wrapped_s)
}

impl Deserializable for UnescapedString {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        let str = String::deserialize(value, name, diagnostics)?;

        match unescape_str(str) {
            Ok(s) => Some(Self(s)),
            Err(e) => {
                diagnostics.push(DeserializationDiagnostic::new(format!("{e}")));
                None
            }
        }
    }
}

impl From<UnescapedString> for String {
    fn from(value: UnescapedString) -> Self {
        value.0
    }
}

impl From<String> for UnescapedString {
    fn from(value: String) -> Self {
        Self(value)
    }
}
impl From<&'static str> for UnescapedString {
    fn from(value: &'static str) -> Self {
        Self(value.to_owned())
    }
}

/// `UnescapedString` is transparent for JSON Schema - it generates a string
/// schema. This is because it's marked `#[serde(transparent)]` and is just a
/// newtype wrapper around `String`.
impl JsonSchema for UnescapedString {
    fn schema_name() -> String {
        "String".to_string()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        String::json_schema(generator)
    }
}

#[cfg(test)]
mod tests {
    use biome_deserialize::{
        Deserializable, DeserializableValue, DeserializationDiagnostic, DeserializationVisitor,
        Deserialized, Text, TextRange, VisitableType,
    };
    use proptest::{
        prelude::*,
        test_runner::{Config as ProptestConfig, FileFailurePersistence, TestRunner},
    };
    use schemars::schema_for;

    use super::UnescapedString;

    #[derive(Debug, Clone)]
    enum JsonStringAtom {
        Plain(&'static str),
        Escape(&'static str, &'static str),
    }

    impl JsonStringAtom {
        fn raw(&self) -> &'static str {
            match self {
                Self::Plain(text) | Self::Escape(text, _) => text,
            }
        }

        fn decoded(&self) -> &'static str {
            match self {
                Self::Plain(text) | Self::Escape(_, text) => text,
            }
        }
    }

    fn json_string_atom() -> impl Strategy<Value = JsonStringAtom> {
        prop_oneof![
            Just(JsonStringAtom::Plain("")),
            Just(JsonStringAtom::Plain("turbo")),
            Just(JsonStringAtom::Plain("path/to/file")),
            Just(JsonStringAtom::Plain("café")),
            Just(JsonStringAtom::Plain("日本語")),
            Just(JsonStringAtom::Plain("€")),
            Just(JsonStringAtom::Plain("🚀")),
            Just(JsonStringAtom::Plain("𝄞")),
            Just(JsonStringAtom::Escape(r#"\""#, "\"")),
            Just(JsonStringAtom::Escape(r"\\", "\\")),
            Just(JsonStringAtom::Escape(r"\/", "/")),
            Just(JsonStringAtom::Escape(r"\b", "\u{0008}")),
            Just(JsonStringAtom::Escape(r"\f", "\u{000C}")),
            Just(JsonStringAtom::Escape(r"\n", "\n")),
            Just(JsonStringAtom::Escape(r"\r", "\r")),
            Just(JsonStringAtom::Escape(r"\t", "\t")),
            Just(JsonStringAtom::Escape(r"\r\n", "\r\n")),
            Just(JsonStringAtom::Escape(r"\u0000", "\0")),
            Just(JsonStringAtom::Escape(r"\u001f", "\u{001f}")),
            Just(JsonStringAtom::Escape(r"\u0041", "A")),
            Just(JsonStringAtom::Escape(r"\u00e9", "é")),
            Just(JsonStringAtom::Escape(r"\u65E5", "日")),
            Just(JsonStringAtom::Escape(r"\uD83D\uDE00", "😀")),
            Just(JsonStringAtom::Escape(r"\uD834\uDD1E", "𝄞")),
        ]
    }

    fn json_padding() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            Just(""),
            Just("  "),
            Just("\n"),
            Just("\r\n"),
            Just("\r\n  \t"),
        ]
    }

    fn deserialize_via_biome(source: &str) -> Deserialized<UnescapedString> {
        // Only called on terminated JSON literals in unit tests for this crate.
        #[allow(clippy::disallowed_methods)]
        biome_deserialize::json::deserialize_from_str::<UnescapedString>(source)
    }

    struct SyntheticToken {
        kind: VisitableType,
        text: Option<Text>,
        range: TextRange,
    }

    impl DeserializableValue for SyntheticToken {
        fn range(&self) -> TextRange {
            self.range
        }

        fn deserialize<V: DeserializationVisitor>(
            &self,
            visitor: V,
            name: &str,
            diagnostics: &mut Vec<DeserializationDiagnostic>,
        ) -> Option<V::Output> {
            match self.kind {
                VisitableType::NULL => visitor.visit_null(self.range, name, diagnostics),
                VisitableType::BOOL => visitor.visit_bool(true, self.range, name, diagnostics),
                VisitableType::STR => visitor.visit_str(
                    self.text.clone().expect("STR token requires text"),
                    self.range,
                    name,
                    diagnostics,
                ),
                _ => None,
            }
        }

        fn visitable_type(&self) -> Option<VisitableType> {
            Some(self.kind)
        }
    }

    fn assert_unescape_matches_oracle(
        atoms: &[JsonStringAtom],
        leading: &str,
        trailing: &str,
    ) -> Result<(), TestCaseError> {
        let mut raw_inner = String::new();
        let mut expected = String::new();
        for atom in atoms {
            raw_inner.push_str(atom.raw());
            expected.push_str(atom.decoded());
        }
        let quoted = format!("\"{raw_inner}\"");
        let oracle: String = serde_json::from_str(&quoted)
            .expect("generated JSON string literal must be valid JSON");
        prop_assert_eq!(&expected, &oracle);

        let from_escaped = UnescapedString::from_escaped(raw_inner)
            .expect("from_escaped must decode valid JSON string escapes");
        prop_assert_eq!(from_escaped.as_ref(), oracle.as_str());

        let padded = format!("{leading}{quoted}{trailing}");
        let biome_result = deserialize_via_biome(&padded);
        prop_assert!(
            !biome_result.has_errors() && biome_result.diagnostics().is_empty(),
            "expected no biome diagnostics for {padded:?}, got {:?}",
            biome_result.diagnostics()
        );
        let biome_value = biome_result
            .into_deserialized()
            .expect("biome must deserialize valid JSON string");
        prop_assert_eq!(biome_value.as_ref(), oracle.as_str());
        Ok(())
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

    proptest! {
        #![proptest_config(proptest_config(64))]

        #[test]
        fn proptest_from_escaped_and_biome_deserialize_match_json_oracle(
            atoms in prop::collection::vec(json_string_atom(), 0..12),
            leading in json_padding(),
            trailing in json_padding(),
        ) {
            assert_unescape_matches_oracle(&atoms, leading, trailing)?;
        }
    }

    #[test]
    #[ignore = "extended proptest exploration"]
    fn extended_unescape_exploration() {
        let mut runner = TestRunner::new(proptest_config(512));
        runner
            .run(
                &(
                    prop::collection::vec(json_string_atom(), 0..16),
                    json_padding(),
                    json_padding(),
                ),
                |(atoms, leading, trailing)| {
                    assert_unescape_matches_oracle(&atoms, leading, trailing)
                },
            )
            .unwrap();
    }

    #[test]
    fn invalid_escapes_and_non_string_values_report_semantic_errors() {
        for raw_invalid in [
            r"\q",
            r"\u12",
            r"\u123g",
            r"\uD800",
            r"\uDC00",
            r"\uDC00\uD800",
            r"trailing\",
            "unescaped\"quote",
            "raw\nnewline",
            "raw\r\ncrlf",
            "raw\ttab",
            "raw\0nul",
        ] {
            assert!(
                UnescapedString::from_escaped(raw_invalid.to_owned()).is_err(),
                "expected from_escaped to reject {raw_invalid:?}"
            );
        }

        for raw_invalid_escape in [
            r"\q",
            r"日本語\q🚀",
            r"\u12",
            r"\u123g",
            r"\uD800",
            r"\uDC00",
            r"\uDC00\uD800",
        ] {
            let source = format!("\r\n  \"{raw_invalid_escape}\"\r\n");
            let result = deserialize_via_biome(&source);
            assert!(
                result.has_errors(),
                "expected semantic error diagnostic for {source:?}"
            );
            assert!(
                result.into_deserialized().is_none(),
                "expected biome deserialization to fail for {source:?}"
            );
        }

        for token in ["123", "true", "null", "[]", "{}"] {
            let source = format!("\r\n  {token}\r\n");
            let result = deserialize_via_biome(&source);
            assert!(result.has_errors(), "expected non-string {token} to error");
            assert!(
                result.into_deserialized().is_none(),
                "expected non-string {token} to return None"
            );
        }

        // Direct Deserializable checks preserve the original byte range when
        // biome accepts syntactically valid \uXXXX tokens (such as lone or
        // reversed UTF-16 surrogates) that fail JSON unescaping in visit_str.
        let prefix = "\r\n// 日本語 🚀\r\n  ";
        for raw_invalid_surrogate in [r"\uD800", r"\uDC00", r"\uDC00\uD800", r"日本語\uD800🚀"]
        {
            let quoted = format!("\"{raw_invalid_surrogate}\"");
            let start = prefix.len();
            let end = start + quoted.len();
            let range = TextRange::new(start.try_into().unwrap(), end.try_into().unwrap());
            #[allow(clippy::disallowed_methods)]
            let raw_text = biome_deserialize::json::deserialize_from_str::<Text>(&quoted)
                .into_deserialized()
                .expect("biome accepts syntactically valid 4-hex unicode escapes");

            let mut diagnostics = Vec::new();
            let value = UnescapedString::deserialize(
                &SyntheticToken {
                    kind: VisitableType::STR,
                    text: Some(raw_text),
                    range,
                },
                "field",
                &mut diagnostics,
            );
            assert!(value.is_none());
            assert_eq!(diagnostics.len(), 1);
            let serialized = serde_json::to_value(&diagnostics[0]).unwrap();
            assert!(
                serialized["reason"].is_object() || serialized["reason"].is_string(),
                "expected semantic error diagnostic reason, got {serialized}"
            );
            // UnescapedString currently constructs DeserializationDiagnostic::new
            // without attaching a source range; verify it stays unset rather than
            // emitting a shifted range.
            assert!(serialized["range"].is_null());
        }

        for (kind, token) in [(VisitableType::BOOL, "true"), (VisitableType::NULL, "null")] {
            let source = format!("{prefix}{token}\r\n");
            let start = prefix.len();
            let end = start + token.len();
            let range = TextRange::new(start.try_into().unwrap(), end.try_into().unwrap());
            let mut diagnostics = Vec::new();
            let value = UnescapedString::deserialize(
                &SyntheticToken {
                    kind,
                    text: None,
                    range,
                },
                "field",
                &mut diagnostics,
            );
            assert!(value.is_none());
            assert_eq!(diagnostics.len(), 1);
            let serialized = serde_json::to_value(&diagnostics[0]).unwrap();
            assert_eq!(serialized["range"], serde_json::json!([start, end]));
            assert_eq!(&source[start..end], token);
        }
    }

    #[test]
    fn serde_and_json_schema_are_transparent() {
        let raw = "café 日本語 🚀\r\n\"quoted\"\\path";
        let wrapped = UnescapedString::from(raw.to_owned());
        let serialized = serde_json::to_string(&wrapped).unwrap();
        assert_eq!(serialized, serde_json::to_string(raw).unwrap());
        let round_tripped: UnescapedString = serde_json::from_str(&serialized).unwrap();
        assert_eq!(round_tripped, wrapped);

        assert_eq!(schema_for!(UnescapedString), schema_for!(String));
    }
}
