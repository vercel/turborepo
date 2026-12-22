//! Diagnostic utilities to preserve source for more actionable error messages
//! Used in conjunction with `miette` to include source snippets in errors.
//! Any parsing of files should attempt to produce value of `Spanned<T>` so if
//! we need to reference where T came from the span is available.

// miette's derive macro causes false positives for this lint
#![allow(unused_assignments)]

pub mod json;

use std::{
    fmt::Display,
    iter,
    iter::Once,
    ops::{Deref, DerefMut, Range},
    sync::Arc,
};

use biome_deserialize::{Deserializable, DeserializableValue, DeserializationDiagnostic};
use miette::{Diagnostic, NamedSource, SourceSpan};
use schemars::{JsonSchema, r#gen::SchemaGenerator, schema::Schema};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;

/// Base URL for links supplied in error messages. You can use the TURBO_SITE
/// environment variable at compile time to set a base URL for easier debugging.
///
/// When TURBO_SITE is not provided at compile time, the production site will be
/// used.
pub const TURBO_SITE: &str = match option_env!("TURBO_SITE") {
    Some(url) => url,
    None => "https://turborepo.dev",
};

/// Maximum number of individual parse diagnostics retained for a single file.
pub const MAX_PARSE_DIAGNOSTICS: usize = 50;

/// Maximum aggregate byte size of diagnostic messages retained for a single
/// file.
pub const MAX_PARSE_DIAGNOSTIC_MESSAGE_BYTES: usize = 64 * 1024;

/// A little helper to convert from biome's syntax errors to miette.
#[derive(Debug, Error, Diagnostic)]
#[error("{message}")]
pub struct ParseDiagnostic {
    message: String,
    #[source_code]
    source_code: Option<Arc<NamedSource<Arc<str>>>>,
    #[label]
    label: Option<SourceSpan>,
}

impl ParseDiagnostic {
    pub fn new(
        message: String,
        path: &str,
        source: impl Into<Arc<str>>,
        span: Option<Range<usize>>,
    ) -> Self {
        Self::with_shared_source(
            message,
            Arc::new(NamedSource::new(path, source.into())),
            span,
        )
    }

    pub fn with_shared_source(
        message: String,
        source_code: Arc<NamedSource<Arc<str>>>,
        span: Option<Range<usize>>,
    ) -> Self {
        Self {
            message,
            source_code: Some(source_code),
            label: span.map(|span| (span.start, span.len()).into()),
        }
    }

    pub fn without_source(message: String) -> Self {
        Self {
            message,
            source_code: None,
            label: None,
        }
    }

    /// Converts biome diagnostics into `ParseDiagnostic` entries that share a
    /// single source buffer, bounding diagnostic count and aggregate message
    /// bytes.
    pub fn from_biome_diagnostics<D>(
        diagnostics: impl IntoIterator<Item = D>,
        path: &str,
        source: &str,
    ) -> Vec<Self>
    where
        D: AsRef<dyn biome_diagnostics::Diagnostic>,
    {
        Self::from_biome_diagnostics_bounded(
            diagnostics,
            path,
            source,
            MAX_PARSE_DIAGNOSTICS,
            MAX_PARSE_DIAGNOSTIC_MESSAGE_BYTES,
        )
    }

    pub fn from_biome_diagnostics_bounded<D>(
        diagnostics: impl IntoIterator<Item = D>,
        path: &str,
        source: &str,
        max_diagnostics: usize,
        max_message_bytes: usize,
    ) -> Vec<Self>
    where
        D: AsRef<dyn biome_diagnostics::Diagnostic>,
    {
        let mut iter = diagnostics.into_iter().peekable();
        if iter.peek().is_none() {
            return Vec::new();
        }

        let shared_source = Arc::new(NamedSource::new(path, Arc::<str>::from(source)));
        let mut result = Vec::new();
        let mut total_message_bytes = 0usize;
        let mut truncated = false;

        for item in iter {
            if result.len() >= max_diagnostics {
                truncated = true;
                break;
            }

            let diagnostic = item.as_ref();
            let raw_message = BiomeMessage(diagnostic).to_string();
            let message = if result.is_empty() {
                truncate_message(raw_message, max_message_bytes)
            } else if total_message_bytes.saturating_add(raw_message.len()) > max_message_bytes {
                truncated = true;
                break;
            } else {
                raw_message
            };

            total_message_bytes = total_message_bytes.saturating_add(message.len());
            let span = diagnostic.location().span.map(|span| {
                let start: usize = span.start().into();
                let end: usize = span.end().into();
                start..end
            });
            result.push(Self::with_shared_source(
                message,
                Arc::clone(&shared_source),
                span,
            ));
        }

        if truncated {
            let notice = if result.is_empty() {
                "Errors omitted due to diagnostic limit.".to_string()
            } else {
                format!(
                    "Additional errors omitted (showing first {}).",
                    result.len()
                )
            };
            result.push(Self::without_source(notice));
        }

        result
    }
}

fn truncate_message(mut message: String, max_bytes: usize) -> String {
    if message.len() <= max_bytes {
        return message;
    }
    let mut end = max_bytes;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    message.truncate(end);
    message.push_str("...");
    message
}

struct BiomeMessage<'a, T: ?Sized>(&'a T);

impl<T: biome_diagnostics::Diagnostic + ?Sized> Display for BiomeMessage<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.description(f)
    }
}

impl<T: biome_diagnostics::Diagnostic + ?Sized> From<&'_ T> for ParseDiagnostic {
    fn from(diagnostic: &T) -> Self {
        let location = diagnostic.location();
        let message = BiomeMessage(diagnostic).to_string();
        let path = location
            .resource
            .and_then(|r| r.as_file().map(|p| p.to_string()))
            .unwrap_or_default();
        let source_code = location
            .source_code
            .map(|s| Arc::new(NamedSource::new(path, Arc::<str>::from(s.text))));
        Self {
            message,
            source_code,
            label: location.span.map(|span| {
                let start: usize = span.start().into();
                let len: usize = span.len().into();
                (start, len).into()
            }),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize, Eq)]
#[serde(transparent)]
pub struct Spanned<T> {
    pub value: T,
    #[serde(skip)]
    pub range: Option<Range<usize>>,
    #[serde(skip)]
    pub path: Option<Arc<str>>,
    #[serde(skip)]
    pub text: Option<Arc<str>>,
}

/// `Spanned<T>` is transparent for JSON Schema - it generates the same schema
/// as `T`. This is because `Spanned` is marked `#[serde(transparent)]` and only
/// adds source location metadata that is not serialized.
impl<T: JsonSchema> JsonSchema for Spanned<T> {
    fn schema_name() -> String {
        T::schema_name()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        T::json_schema(generator)
    }
}

/// `Spanned<T>` is transparent for TypeScript - it generates the same type as
/// `T`.
impl<T: TS + 'static> TS for Spanned<T> {
    type WithoutGenerics = T::WithoutGenerics;
    type OptionInnerType = Self;

    fn name() -> String {
        T::name()
    }

    fn decl() -> String {
        T::decl()
    }

    fn decl_concrete() -> String {
        T::decl_concrete()
    }

    fn inline() -> String {
        T::inline()
    }

    fn inline_flattened() -> String {
        T::inline_flattened()
    }

    fn dependencies() -> Vec<ts_rs::Dependency> {
        T::dependencies()
    }
}

impl<T> IntoIterator for Spanned<T> {
    type Item = T;
    type IntoIter = Once<T>;

    fn into_iter(self) -> Self::IntoIter {
        iter::once(self.value)
    }
}

impl<'a, T> IntoIterator for &'a Spanned<T> {
    type Item = &'a T;
    type IntoIter = Once<&'a T>;

    fn into_iter(self) -> Self::IntoIter {
        iter::once(&self.value)
    }
}

impl<T: Deserializable> Deserializable for Spanned<T> {
    fn deserialize(
        value: &impl DeserializableValue,
        name: &str,
        diagnostics: &mut Vec<DeserializationDiagnostic>,
    ) -> Option<Self> {
        let range = value.range();
        let value = T::deserialize(value, name, diagnostics)?;
        Some(Spanned {
            value,
            range: Some(range.into()),
            path: None,
            text: None,
        })
    }
}

impl Spanned<String> {
    pub fn as_str(&self) -> &str {
        self.value.as_str()
    }
}

impl<T> Spanned<T> {
    pub fn new(t: T) -> Self {
        Self {
            value: t,
            range: None,
            path: None,
            text: None,
        }
    }

    pub fn with_text(self, text: impl Into<Arc<str>>) -> Self {
        Self {
            text: Some(text.into()),
            ..self
        }
    }

    pub fn with_range(self, range: impl Into<Range<usize>>) -> Self {
        Self {
            range: Some(range.into()),
            ..self
        }
    }

    pub fn with_path(self, path: Arc<str>) -> Self {
        Self {
            path: Some(path),
            ..self
        }
    }

    pub fn into_inner(self) -> T {
        self.value
    }

    pub fn as_ref(&self) -> Spanned<&T> {
        Spanned {
            value: &self.value,
            range: self.range.clone(),
            path: self.path.clone(),
            text: self.text.clone(),
        }
    }

    /// Splits out the span info from the value.
    pub fn split(self) -> (T, Spanned<()>) {
        (
            self.value,
            Spanned {
                value: (),
                range: self.range,
                path: self.path,
                text: self.text,
            },
        )
    }

    /// Gets a ref to the inner value
    pub fn as_inner(&self) -> &T {
        &self.value
    }

    /// Replaces the old value with a new one
    pub fn to<U>(&self, value: U) -> Spanned<U> {
        Spanned {
            value,
            range: self.range.clone(),
            path: self.path.clone(),
            text: self.text.clone(),
        }
    }

    /// Gets the span and the text if both exist. If either doesn't exist, we
    /// return `None` for the span and an empty string for the text, since
    /// miette doesn't accept an `Option<String>` for `#[source_code]`
    pub fn span_and_text(&self, default_path: &str) -> (Option<SourceSpan>, NamedSource<String>) {
        let path = self.path.as_ref().map_or(default_path, |p| p.as_ref());
        match self.range.clone().zip(self.text.as_ref()) {
            Some((range, text)) => (Some(range.into()), NamedSource::new(path, text.to_string())),
            None => (None, NamedSource::new(path, Default::default())),
        }
    }

    /// Gets the span and a shared source buffer if both exist. If either
    /// doesn't exist, returns `None` for the span and an empty shared source so
    /// multiple diagnostics can share one file buffer without copying its text.
    pub fn span_and_shared_text(
        &self,
        default_path: &str,
    ) -> (Option<SourceSpan>, NamedSource<Arc<str>>) {
        let path = self.path.as_ref().map_or(default_path, |p| p.as_ref());
        match self.range.clone().zip(self.text.as_ref()) {
            Some((range, text)) => (Some(range.into()), NamedSource::new(path, Arc::clone(text))),
            None => (None, NamedSource::new(path, Arc::<str>::from(""))),
        }
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Spanned<U> {
        Spanned {
            value: f(self.value),
            range: self.range,
            path: self.path,
            text: self.text,
        }
    }

    /// Gets a mutable ref to the inner value
    pub fn as_inner_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

impl<T> Deref for Spanned<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> DerefMut for Spanned<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

pub trait WithMetadata {
    fn add_text(&mut self, text: Arc<str>);
    fn add_path(&mut self, path: Arc<str>);
}

impl<T> WithMetadata for Spanned<T> {
    fn add_text(&mut self, text: Arc<str>) {
        self.text = Some(text);
    }

    fn add_path(&mut self, path: Arc<str>) {
        self.path = Some(path);
    }
}

impl<T: WithMetadata> WithMetadata for Option<T> {
    fn add_text(&mut self, text: Arc<str>) {
        if let Some(inner) = self {
            inner.add_text(text);
        }
    }

    fn add_path(&mut self, path: Arc<str>) {
        if let Some(inner) = self {
            inner.add_path(path);
        }
    }
}

impl<T: WithMetadata> WithMetadata for Vec<T> {
    fn add_text(&mut self, text: Arc<str>) {
        for item in self {
            item.add_text(text.clone());
        }
    }

    fn add_path(&mut self, path: Arc<str>) {
        for item in self {
            item.add_path(path.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use biome_deserialize::DeserializationDiagnostic;
    use biome_diagnostics::Error;
    use miette::Diagnostic as _;
    use serde_json::json;
    use test_case::test_case;

    use crate::{ParseDiagnostic, Spanned};

    #[test_case(Spanned { value: 10, range: Some(0..2), path: None, text: None }, "10")]
    #[test_case(Spanned { value: "hello world", range: None, path: None, text: Some(Arc::from("hello world")) }, "\"hello world\"")]
    #[test_case(Spanned { value: json!({ "name": "George", "age": 100 }), range: None, path: None, text: Some(Arc::from("hello world")) }, "{\"name\":\"George\",\"age\":100}")]
    fn test_serialize_spanned<T>(spanned_value: Spanned<T>, expected: &str)
    where
        T: serde::Serialize,
    {
        let actual = serde_json::to_string(&spanned_value).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_from_biome_diagnostics_empty() {
        let diags =
            ParseDiagnostic::from_biome_diagnostics(Vec::<Error>::new(), "turbo.json", "{}");
        assert!(diags.is_empty());
    }

    #[test]
    fn test_from_biome_diagnostics_shares_source_and_caps_count() {
        let errors: Vec<Error> = (0..10)
            .map(|i| Error::from(DeserializationDiagnostic::new(format!("error {i}"))))
            .collect();
        let source = r#"{"a": 1, "b": 2}"#;
        let diags =
            ParseDiagnostic::from_biome_diagnostics_bounded(errors, "turbo.json", source, 3, 1024);

        assert_eq!(diags.len(), 4);
        assert_eq!(diags[0].to_string(), "error 0");
        assert_eq!(diags[2].to_string(), "error 2");
        assert_eq!(
            diags[3].to_string(),
            "Additional errors omitted (showing first 3)."
        );
        assert!(diags[3].source_code().is_none());

        let ptr0 = diags[0]
            .source_code()
            .unwrap()
            .read_span(&(0, 1).into(), 0, 0)
            .unwrap()
            .data()
            .as_ptr();
        let ptr1 = diags[1]
            .source_code()
            .unwrap()
            .read_span(&(0, 1).into(), 0, 0)
            .unwrap()
            .data()
            .as_ptr();
        let ptr2 = diags[2]
            .source_code()
            .unwrap()
            .read_span(&(0, 1).into(), 0, 0)
            .unwrap()
            .data()
            .as_ptr();
        assert_eq!(ptr0, ptr1);
        assert_eq!(ptr1, ptr2);
    }

    #[test]
    fn test_from_biome_diagnostics_caps_message_bytes_and_utf8_boundaries() {
        let errors = vec![
            Error::from(DeserializationDiagnostic::new("日本語日本語")),
            Error::from(DeserializationDiagnostic::new("second error")),
        ];
        // "日本語" is 9 bytes; a 7-byte cap must walk back to byte 6 ("日本").
        let diags =
            ParseDiagnostic::from_biome_diagnostics_bounded(errors, "turbo.json", "{}", 10, 7);

        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].to_string(), "日本...");
        assert_eq!(
            diags[1].to_string(),
            "Additional errors omitted (showing first 1)."
        );
    }

    #[test]
    fn test_from_biome_diagnostics_zero_cap() {
        let errors = vec![Error::from(DeserializationDiagnostic::new("error 0"))];
        let diags =
            ParseDiagnostic::from_biome_diagnostics_bounded(errors, "turbo.json", "{}", 0, 1024);

        assert_eq!(diags.len(), 1);
        assert_eq!(
            diags[0].to_string(),
            "Errors omitted due to diagnostic limit."
        );
        assert!(diags[0].source_code().is_none());
    }

    #[test]
    fn test_spanned_span_and_shared_text_shares_source_buffer() {
        let source: Arc<str> = Arc::from(r#"{"tasks":{"dev":{"persistent":true}}}"#);
        let spanned = Spanned::new(())
            .with_path(Arc::from("turbo.json"))
            .with_range(10..15)
            .with_text(Arc::clone(&source));

        let (span1, text1) = spanned.span_and_shared_text("default.json");
        let (span2, text2) = spanned.span_and_shared_text("default.json");

        assert_eq!(span1, Some((10..15).into()));
        assert_eq!(span2, span1);
        assert_eq!(text1.name(), "turbo.json");
        assert!(Arc::ptr_eq(&source, text1.inner()));
        assert!(Arc::ptr_eq(text1.inner(), text2.inner()));
    }

    #[test]
    fn test_spanned_span_and_shared_text_missing_metadata() {
        let spanned = Spanned::new(());
        let (span, text) = spanned.span_and_shared_text("turbo.json");

        assert!(span.is_none());
        assert_eq!(text.name(), "turbo.json");
        assert!(text.inner().is_empty());
    }
}
