//! Parsers for task field entries: globs, env patterns, and `dependsOn`
//! entries.
//!
//! Each entry parses from the spanned value read out of `turbo.json` so that
//! invalid syntax reports the position of the offending value.

use camino::Utf8Path;
use turbopath::RelativeUnixPath;
use turborepo_spanned::Spanned;
use turborepo_task_id::TaskName;
use turborepo_unescape::UnescapedString;

use crate::{
    ENV_PIPELINE_DELIMITER,
    error::{Error, InvalidEnvPrefixError},
    validator::TOPOLOGICAL_PIPELINE_DELIMITER,
};

pub(crate) const TURBO_DEFAULT: &str = "$TURBO_DEFAULT$";
pub(crate) const TURBO_EXTENDS: &str = "$TURBO_EXTENDS$";
const TURBO_ROOT: &str = "$TURBO_ROOT$";
const TURBO_ROOT_SLASH: &str = "$TURBO_ROOT$/";

/// Removes the first `$TURBO_EXTENDS$` marker from a list and reports whether
/// one was present.
pub(crate) fn extract_turbo_extends<T>(
    mut items: Vec<Spanned<T>>,
    is_marker: impl Fn(&T) -> bool,
) -> (Vec<Spanned<T>>, bool) {
    if let Some(pos) = items.iter().position(|item| is_marker(item.as_inner())) {
        items.remove(pos);
        (items, true)
    } else {
        (items, false)
    }
}

/// Which task field a glob came from. The field decides the field name used in
/// diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobField {
    Inputs,
    Outputs,
}

impl GlobField {
    fn as_str(self) -> &'static str {
        match self {
            GlobField::Inputs => "inputs",
            GlobField::Outputs => "outputs",
        }
    }
}

/// A parsed task glob with its `$TURBO_ROOT$` prefix and `!` negation
/// separated from the pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct Glob {
    glob: String,
    negated: bool,
    turbo_root: bool,
}

impl Glob {
    /// Parses a glob from `inputs`.
    pub fn parse_input(value: Spanned<UnescapedString>) -> Result<Self, Error> {
        Self::parse(value, GlobField::Inputs)
    }

    /// Parses a glob from `outputs`.
    pub fn parse_output(value: Spanned<UnescapedString>) -> Result<Self, Error> {
        Self::parse(value, GlobField::Outputs)
    }

    fn parse(value: Spanned<UnescapedString>, field: GlobField) -> Result<Self, Error> {
        let mut negated = false;
        let mut turbo_root = false;

        let without_negation = if let Some(value) = value.strip_prefix('!') {
            negated = true;
            value
        } else {
            value.as_str()
        };

        let glob = if let Some(stripped) = without_negation.strip_prefix(TURBO_ROOT_SLASH) {
            if stripped.contains(TURBO_ROOT) {
                let (span, text) = value.span_and_text("turbo.json");
                return Err(Error::InvalidTurboRootUse { span, text });
            }
            turbo_root = true;
            stripped
        } else if without_negation.starts_with(TURBO_ROOT) {
            // Leading $TURBO_ROOT$ without slash
            let (span, text) = value.span_and_text("turbo.json");
            return Err(Error::InvalidTurboRootNeedsSlash { span, text });
        } else if without_negation.contains(TURBO_ROOT) {
            // non leading $TURBO_ROOT$
            let (span, text) = value.span_and_text("turbo.json");
            return Err(Error::InvalidTurboRootUse { span, text });
        } else {
            without_negation
        };

        if Utf8Path::new(glob).is_absolute() {
            let (span, text) = value.span_and_text("turbo.json");
            return Err(Error::AbsolutePathInConfig {
                field: field.as_str(),
                span,
                text,
            });
        }

        Ok(Glob {
            glob: glob.to_owned(),
            negated,
            turbo_root,
        })
    }

    pub(crate) fn is_negated(&self) -> bool {
        self.negated
    }

    /// Creates a resolved glob string with the actual path.
    pub fn resolve(&self, turbo_root_path: &RelativeUnixPath) -> String {
        let prefix = if self.negated { "!" } else { "" };

        let glob = &self.glob;
        if self.turbo_root {
            format!("{prefix}{turbo_root_path}/{glob}")
        } else {
            format!("{prefix}{glob}")
        }
    }
}

/// Parses a list of globs and extracts the `$TURBO_EXTENDS$` marker.
pub(crate) fn parse_globs(
    raw: Vec<Spanned<UnescapedString>>,
    field: GlobField,
) -> Result<(Vec<Glob>, bool), Error> {
    let (items, extends) = extract_turbo_extends(raw, |value| value.as_str() == TURBO_EXTENDS);
    let globs = items
        .into_iter()
        .map(|value| Glob::parse(value, field))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((globs, extends))
}

/// A parsed environment variable name or wildcard pattern.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EnvPattern(String);

impl EnvPattern {
    /// Parses one environment variable pattern, rejecting the legacy `$`
    /// prefix. `key` names the field in diagnostics.
    pub fn parse(value: Spanned<UnescapedString>, key: &str) -> Result<Self, Error> {
        if value.starts_with(ENV_PIPELINE_DELIMITER) {
            let (span, text) = value.span_and_text("turbo.json");
            return Err(Error::InvalidEnvPrefix(Box::new(InvalidEnvPrefixError {
                key: key.to_string(),
                value: value.as_str().to_string(),
                span,
                text,
                env_pipeline_delimiter: ENV_PIPELINE_DELIMITER,
            })));
        }
        Ok(EnvPattern(String::from(value.into_inner())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl From<&str> for EnvPattern {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<String> for EnvPattern {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<EnvPattern> for String {
    fn from(value: EnvPattern) -> Self {
        value.0
    }
}

/// Parses a list of env patterns and extracts the `$TURBO_EXTENDS$` marker.
/// The parsed patterns are sorted to keep hashing stable.
pub(crate) fn parse_env_patterns(
    raw: Vec<Spanned<UnescapedString>>,
    key: &str,
) -> Result<(Vec<EnvPattern>, bool), Error> {
    let (items, extends) = extract_turbo_extends(raw, |value| value.as_str() == TURBO_EXTENDS);
    let mut patterns = items
        .into_iter()
        .map(|value| EnvPattern::parse(value, key))
        .collect::<Result<Vec<_>, _>>()?;
    patterns.sort();
    Ok((patterns, extends))
}

/// A parsed `dependsOn` entry: an optional topological `^` prefix and the task
/// name it selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependsOnEntry {
    task: TaskName<'static>,
    topological: bool,
}

impl DependsOnEntry {
    /// Parses one `dependsOn` entry, rejecting the legacy `$` prefix on the
    /// selected task name even after a `^` prefix.
    pub fn parse(value: Spanned<UnescapedString>) -> Result<Spanned<Self>, Error> {
        let raw = value.as_str();
        let (topological, task) = match raw.strip_prefix(TOPOLOGICAL_PIPELINE_DELIMITER) {
            Some(task) => (true, task),
            None => (false, raw),
        };
        if task.starts_with(ENV_PIPELINE_DELIMITER) {
            let (span, text) = value.span_and_text("turbo.json");
            return Err(Error::InvalidDependsOnValue {
                field: "dependsOn",
                span,
                text,
            });
        }
        Ok(value.to(DependsOnEntry {
            task: TaskName::from(task.to_string()),
            topological,
        }))
    }

    pub fn task(&self) -> &TaskName<'static> {
        &self.task
    }

    pub fn is_topological(&self) -> bool {
        self.topological
    }

    pub fn into_parts(self) -> (TaskName<'static>, bool) {
        (self.task, self.topological)
    }
}

/// Parses a list of `dependsOn` entries and extracts the `$TURBO_EXTENDS$`
/// marker.
pub(crate) fn parse_depends_on(
    raw: Vec<Spanned<UnescapedString>>,
) -> Result<(Vec<Spanned<DependsOnEntry>>, bool), Error> {
    let (items, extends) = extract_turbo_extends(raw, |value| value.as_str() == TURBO_EXTENDS);
    let deps = items
        .into_iter()
        .map(DependsOnEntry::parse)
        .collect::<Result<Vec<_>, _>>()?;
    Ok((deps, extends))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use test_case::test_case;

    use super::*;

    fn spanned(value: &str) -> Spanned<UnescapedString> {
        Spanned::new(UnescapedString::from(value.to_string()))
    }

    fn positioned(value: &str, source: &str) -> Spanned<UnescapedString> {
        let token = format!("\"{value}\"");
        let start = source.find(&token).unwrap();
        let end = start + token.len();
        spanned(value)
            .with_text(Arc::from(source))
            .with_path(Arc::from("turbo.json"))
            .with_range(start..end)
    }

    fn parsed_task(json: &str) -> crate::RawTaskDefinition {
        let root = crate::RawRootTurboJson::parse(json, "turbo.json").unwrap();
        root.tasks
            .unwrap()
            .get(&TaskName::from("build"))
            .unwrap()
            .value
            .clone()
    }

    #[test_case("$TURBO_ROOT$/config.txt", Ok((true, false)) ; "detects turbo root")]
    #[test_case("!$TURBO_ROOT$/README.md", Ok((true, true)) ; "detects negated turbo root")]
    #[test_case("src/**/*.ts", Ok((false, false)) ; "no turbo root")]
    fn test_glob_detection(input: &str, expected: Result<(bool, bool), &str>) {
        let result = Glob::parse_input(spanned(input));

        match expected {
            Ok((turbo_root, negated)) => {
                let glob = result.unwrap();
                assert_eq!(glob.turbo_root, turbo_root);
                assert_eq!(glob.negated, negated);
            }
            Err(_) => assert!(result.is_err()),
        }
    }

    #[test_case("$TURBO_ROOT$config.txt", "must be followed by a '/'" ; "missing slash")]
    #[test_case("../$TURBO_ROOT$/config.txt", "must be used at the start of glob" ; "middle turbo root")]
    #[test_case("$TURBO_ROOT$/$TURBO_ROOT$/config.txt", "must be used at the start of glob" ; "repeated turbo root")]
    fn test_glob_validation_errors(input: &str, expected_error: &str) {
        let source = format!("\"{input}\"");
        let result = Glob::parse_input(positioned(input, &source));

        let err = result.unwrap_err();
        assert!(err.to_string().contains(expected_error));
    }

    #[test]
    fn test_glob_rejects_absolute_path_with_position() {
        let absolute_path = if cfg!(windows) {
            "C:\\win32\\target.txt"
        } else {
            "/etc/passwd"
        };
        let json = serde_json::json!({
            "tasks": {"build": {"outputs": [absolute_path]}}
        })
        .to_string();
        let raw = parsed_task(&json);
        let value = raw.outputs.unwrap().remove(0);
        let err = Glob::parse_output(value).unwrap_err();
        let Error::AbsolutePathInConfig {
            field: "outputs",
            span: Some(span),
            text,
        } = err
        else {
            panic!("expected AbsolutePathInConfig, got {err:?}");
        };
        let labeled = &text.inner()[span.offset()..span.offset() + span.len()];
        assert_eq!(labeled, serde_json::to_string(absolute_path).unwrap());
        assert_eq!(text.name(), "turbo.json");
    }

    #[test_case("$TURBO_ROOT$/config.txt", "../..", "../../config.txt" ; "replace turbo root")]
    #[test_case("!$TURBO_ROOT$/README.md", "../..", "!../../README.md" ; "replace negated turbo root")]
    #[test_case("src/**/*.ts", "../..", "src/**/*.ts" ; "no replacement needed")]
    fn test_glob_resolution(input: &str, replacement: &str, expected: &str) {
        let replacement = RelativeUnixPath::new(replacement).unwrap();
        let glob = Glob::parse_output(spanned(input)).unwrap();
        assert_eq!(glob.resolve(replacement), expected);
    }

    #[test_case("../../target.txt" ; "direct traversal")]
    #[test_case("..///../target.txt" ; "extra slashes")]
    #[test_case("extra/../../target.txt" ; "intermediate directory")]
    #[test_case("./../../target.txt" ; "leading current directory")]
    #[test_case("!../../target.txt" ; "negated traversal")]
    #[test_case("../../{file1,file2,fileN}" ; "brace expansion")]
    fn test_output_globs_allow_parent_directory_segments(input: &str) {
        let result = Glob::parse_output(spanned(input));
        assert!(result.is_ok());
    }

    #[test]
    fn test_output_globs_reject_absolute_path() {
        let absolute_path = if cfg!(windows) {
            "C:\\win32\\target.txt"
        } else {
            "/etc/passwd"
        };
        let result = Glob::parse_output(spanned(absolute_path));
        assert!(matches!(result, Err(Error::AbsolutePathInConfig { .. })));
    }

    #[test]
    fn test_glob_list_extracts_extends_marker() {
        let (globs, extends) = parse_globs(
            vec![
                spanned("dist/**"),
                spanned("$TURBO_EXTENDS$"),
                spanned("!tmp/**"),
            ],
            GlobField::Outputs,
        )
        .unwrap();
        assert!(extends);
        assert_eq!(
            globs
                .iter()
                .map(|glob| glob.resolve(RelativeUnixPath::new("../..").unwrap()))
                .collect::<Vec<_>>(),
            vec!["dist/**".to_string(), "!tmp/**".to_string()]
        );
    }

    #[test]
    fn test_glob_negation_precedes_turbo_root_prefix() {
        let glob = Glob::parse_input(spanned("!$TURBO_ROOT$/cache/**")).unwrap();
        assert!(glob.negated);
        assert!(glob.turbo_root);
        assert_eq!(glob.glob, "cache/**");
    }

    #[test]
    fn test_env_pattern_rejects_pipeline_delimiter_prefix_with_position() {
        let json = r#"{"tasks":{"build":{"env":["NODE_ENV","$FOOBAR"]}}}"#;
        let raw = parsed_task(json);
        let value = raw.env.unwrap().remove(1);
        let err = EnvPattern::parse(value, "env").unwrap_err();
        let Error::InvalidEnvPrefix(err) = err else {
            panic!("expected InvalidEnvPrefix, got {err:?}");
        };
        assert_eq!(err.value, "$FOOBAR");
        assert_eq!(err.key, "env");
        let span = err.span.expect("span");
        let labeled = &err.text.inner()[span.offset()..span.offset() + span.len()];
        assert_eq!(labeled, "\"$FOOBAR\"");
        assert_eq!(err.text.name(), "turbo.json");
    }

    #[test]
    fn test_invalid_env_pattern_renders_positioned_diagnostic() {
        let json =
            "{\n  \"tasks\": {\n    \"build\": {\n      \"env\": [\"$SECRET\"]\n    }\n  }\n}";
        let raw = parsed_task(json);
        let value = raw.env.unwrap().remove(0);
        let err = EnvPattern::parse(value, "env").unwrap_err();
        let report = miette::Report::new(err);
        let mut rendered = String::new();
        miette::NarratableReportHandler::new()
            .render_report(&mut rendered, report.as_ref())
            .unwrap();
        assert!(rendered.contains("Environment variables should not be prefixed"));
        assert!(rendered.contains("variable with invalid prefix declared here"));
        assert!(rendered.contains("\"$SECRET\""));
        assert!(rendered.contains("snippet line 4"));
    }

    #[test]
    fn test_env_patterns_sort_and_extract_extends() {
        let (patterns, extends) = parse_env_patterns(
            vec![
                spanned("NODE_ENV"),
                spanned("$TURBO_EXTENDS$"),
                spanned("API_KEY"),
            ],
            "env",
        )
        .unwrap();
        assert!(extends);
        assert_eq!(
            patterns.iter().map(EnvPattern::as_str).collect::<Vec<_>>(),
            vec!["API_KEY", "NODE_ENV"]
        );
    }

    #[test]
    fn test_env_pattern_keeps_wildcards_and_exclusions() {
        let (patterns, extends) = parse_env_patterns(
            vec![spanned("NEXT_PUBLIC_*"), spanned("!NEXT_PUBLIC_SECRET")],
            "passThroughEnv",
        )
        .unwrap();
        assert!(!extends);
        assert_eq!(
            patterns.iter().map(EnvPattern::as_str).collect::<Vec<_>>(),
            vec!["!NEXT_PUBLIC_SECRET", "NEXT_PUBLIC_*"]
        );
    }

    #[test]
    fn test_depends_on_entry_parses_topological_prefix() {
        let (entry, span) = DependsOnEntry::parse(spanned("^build")).unwrap().split();
        assert!(entry.is_topological());
        assert_eq!(entry.task().to_string(), "build");
        assert!(span.range.is_none());

        let (entry, _) = DependsOnEntry::parse(spanned("pkg#test")).unwrap().split();
        assert!(!entry.is_topological());
        assert_eq!(entry.task().to_string(), "pkg#test");
    }

    #[test_case("$FOO" ; "env prefix")]
    #[test_case("^$FOO" ; "env prefix after topological prefix")]
    fn test_depends_on_entry_rejects_env_prefix_with_position(input: &str) {
        let json = format!(r#"{{"tasks":{{"build":{{"dependsOn":["{input}"]}}}}}}"#);
        let raw = parsed_task(&json);
        let value = raw.depends_on.unwrap().into_inner().remove(0);
        let err = DependsOnEntry::parse(value).unwrap_err();
        let Error::InvalidDependsOnValue {
            field: "dependsOn",
            span: Some(span),
            text,
        } = err
        else {
            panic!("expected InvalidDependsOnValue, got {err:?}");
        };
        let labeled = &text.inner()[span.offset()..span.offset() + span.len()];
        assert_eq!(labeled, format!("\"{input}\""));
        assert_eq!(text.name(), "turbo.json");
    }

    #[test]
    fn test_depends_on_list_extracts_extends_marker() {
        let (deps, extends) = parse_depends_on(vec![
            spanned("^build"),
            spanned("$TURBO_EXTENDS$"),
            spanned("lint"),
        ])
        .unwrap();
        assert!(extends);
        assert_eq!(deps.len(), 2);
        assert!(deps[0].is_topological());
        assert_eq!(deps[0].task().to_string(), "build");
        assert!(!deps[1].is_topological());
        assert_eq!(deps[1].task().to_string(), "lint");
    }

    #[test]
    fn test_depends_on_parser_rejects_marker_with_topological_prefix() {
        let err = DependsOnEntry::parse(spanned("^$TURBO_EXTENDS$")).unwrap_err();
        assert!(matches!(err, Error::InvalidDependsOnValue { .. }));
    }
}
