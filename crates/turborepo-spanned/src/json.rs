//! JSONC deserialization helpers backed by `jsonc-parser`.
//!
//! The parser builds an AST carrying source ranges and supports comments and
//! trailing commas. Deserialization walks that AST directly, emitting
//! diagnostics that share a single source buffer in callers.

use std::borrow::Cow;

use jsonc_parser::{
    CollectOptions, ParseOptions,
    ast::{ObjectPropName, Value},
    common::Range as AstRange,
};

use crate::{
    Deserializable, DeserializableValue, DeserializationDiagnostic, DeserializationVisitor,
    MAX_PARSE_DIAGNOSTICS, TextRange, VisitableType,
};

/// Parser options for `deserialize_from_json_str`.
#[derive(Debug, Clone, Copy)]
pub struct JsonParserOptions {
    allow_comments: bool,
    allow_trailing_commas: bool,
}

impl Default for JsonParserOptions {
    fn default() -> Self {
        Self {
            allow_comments: false,
            allow_trailing_commas: false,
        }
    }
}

impl JsonParserOptions {

    pub fn with_allow_comments(mut self) -> Self {
        self.allow_comments = true;
        self
    }

    pub fn with_allow_trailing_commas(mut self) -> Self {
        self.allow_trailing_commas = true;
        self
    }
}

fn neutralize_surrogates(source: &str) -> Cow<'_, str> {
    let bytes = source.as_bytes();
    let mut output: Option<String> = None;
    let mut index = 0;
    while index + 5 < bytes.len() {
        if bytes[index] == b'\\'
            && bytes[index + 1] == b'u'
            && let Ok(hex) = std::str::from_utf8(&bytes[index + 2..index + 6])
            && let Ok(value) = u32::from_str_radix(hex, 16)
            && (0xD800..=0xDFFF).contains(&value)
        {
            output
                .get_or_insert_with(|| source.to_owned())
                .replace_range(index + 2..index + 6, "FFFD");
        }
        index += 1;
    }
    match output {
        Some(output) => Cow::Owned(output),
        None => Cow::Borrowed(source),
    }
}

fn string_inner(source: &str, range: AstRange) -> &str {
    if range.end >= range.start.saturating_add(2) {
        source.get(range.start + 1..range.end - 1).unwrap_or("")
    } else {
        ""
    }
}

fn ast_range(range: AstRange) -> TextRange {
    TextRange::new(range.start, range.end)
}

#[derive(Clone, Copy)]
pub struct JsonValue<'a, 'b> {
    node: &'b Value<'a>,
    source: &'a str,
}

#[derive(Clone, Copy)]
pub struct JsonKey<'a, 'b> {
    name: &'b ObjectPropName<'a>,
    source: &'a str,
}

impl<'a, 'b> JsonKey<'a, 'b> {
    fn range_impl(&self) -> TextRange {
        match self.name {
            ObjectPropName::String(lit) => ast_range(lit.range),
            ObjectPropName::Word(word) => ast_range(word.range),
        }
    }

    fn as_str_impl(&self) -> &'a str {
        match self.name {
            ObjectPropName::String(lit) => string_inner(self.source, lit.range),
            ObjectPropName::Word(word) => word.value,
        }
    }
}

impl<'a, 'b> DeserializableValue for JsonKey<'a, 'b> {
    fn range(&self) -> TextRange {
        self.range_impl()
    }

    fn deserialize<V: DeserializationVisitor>(
        &self,
        visitor: V,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<V::Output> {
        visitor.visit_str(self.as_str_impl(), self.range_impl(), name, diagnostics)
    }

    fn visitable_type(&self) -> Option<VisitableType> {
        Some(VisitableType::STR)
    }

    fn as_str(&self) -> Option<&str> {
        Some(self.as_str_impl())
    }
}

impl<'a, 'b> JsonValue<'a, 'b> {
    fn node_range(&self) -> AstRange {
        match self.node {
            Value::StringLit(lit) => lit.range,
            Value::NumberLit(lit) => lit.range,
            Value::BooleanLit(lit) => lit.range,
            Value::Object(obj) => obj.range,
            Value::Array(arr) => arr.range,
            Value::NullKeyword(null) => null.range,
        }
    }
}

impl<'a, 'b> DeserializableValue for JsonValue<'a, 'b> {
    fn range(&self) -> TextRange {
        ast_range(self.node_range())
    }

    fn deserialize<V: DeserializationVisitor>(
        &self,
        visitor: V,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<V::Output> {
        let range = self.range();
        match self.node {
            Value::Array(array) => visitor.visit_array(
                array.elements.iter().map(|node| {
                    Some(JsonValue {
                        node,
                        source: self.source,
                    })
                }),
                range,
                name,
                diagnostics,
            ),
            Value::BooleanLit(value) => {
                visitor.visit_bool(value.value, range, name, diagnostics)
            }
            Value::NullKeyword(_) => visitor.visit_null(range, name, diagnostics),
            Value::NumberLit(number) => {
                visitor.visit_number(number.value, range, name, diagnostics)
            }
            Value::Object(object) => visitor.visit_map(
                object.properties.iter().map(|property| {
                    Some((
                        JsonKey {
                            name: &property.name,
                            source: self.source,
                        },
                        JsonValue {
                            node: &property.value,
                            source: self.source,
                        },
                    ))
                }),
                range,
                name,
                diagnostics,
            ),
            Value::StringLit(lit) => visitor.visit_str(
                string_inner(self.source, lit.range),
                range,
                name,
                diagnostics,
            ),
        }
    }

    fn visitable_type(&self) -> Option<VisitableType> {
        Some(match self.node {
            Value::Array(_) => VisitableType::ARRAY,
            Value::BooleanLit(_) => VisitableType::BOOL,
            Value::NullKeyword(_) => VisitableType::NULL,
            Value::NumberLit(_) => VisitableType::NUMBER,
            Value::Object(_) => VisitableType::MAP,
            Value::StringLit(_) => VisitableType::STR,
        })
    }

    fn as_str(&self) -> Option<&str> {
        match self.node {
            Value::StringLit(lit) => Some(string_inner(self.source, lit.range)),
            _ => None,
        }
    }
}

/// Deserialize a JSONC document into `Output`, returning parse and
/// deserialization diagnostics. Diagnostics carry ranges but no owned source
/// text; callers attach a single shared buffer when rendering.
pub fn deserialize_from_json_str<Output: Deserializable>(
    source: &str,
    options: JsonParserOptions,
    name: &str,
) -> (Option<Output>, Vec<DeserializationDiagnostic>) {
    let parse_options = ParseOptions {
        allow_comments: options.allow_comments,
        allow_loose_object_property_names: false,
        allow_trailing_commas: options.allow_trailing_commas,
    };
    let parser_source = neutralize_surrogates(source);
    let parsed = match jsonc_parser::parse_to_ast(
        parser_source.as_ref(),
        &CollectOptions::default(),
        &parse_options,
    ) {
        Ok(parsed) => parsed,
        Err(error) => {
            let diagnostic = DeserializationDiagnostic::new(error.message).with_range(TextRange::new(
                error.range.start,
                error.range.end,
            ));
            return (None, vec![diagnostic]);
        }
    };
    let Some(root) = parsed.value else {
        return (
            None,
            vec![DeserializationDiagnostic::new("Failed to parse JSON.")],
        );
    };
    let value = JsonValue {
        node: &root,
        source,
    };
    let mut diagnostics = Vec::new();
    let deserialized = Output::deserialize(&value, name, &mut diagnostics);
    diagnostics.truncate(MAX_PARSE_DIAGNOSTICS + 1);
    (deserialized, diagnostics)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, crate::Deserializable, PartialEq, Eq)]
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

        let many_syntax_errors = format!("{{{}}}", ":".repeat(200));
        let (config, syntax_diagnostics) = deserialize_from_json_str::<TestConfig>(
            &many_syntax_errors,
            JsonParserOptions::default(),
            "test.json",
        );
        assert_eq!(config, None);
        assert!(syntax_diagnostics.len() <= MAX_PARSE_DIAGNOSTICS + 1);
        assert!(!syntax_diagnostics.is_empty());
    }
}
